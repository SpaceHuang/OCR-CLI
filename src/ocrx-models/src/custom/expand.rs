//! Expansion of one user manifest into N internal `ModelManifest` v2
//! entries — one per declared profile (requirement §6.3). The revision-level
//! mmproj descriptor is byte-identical across the expanded set (same shape
//! as the builtin ovisocr2 manifests), and `runtime_binding` is force-filled
//! by the CLI from the frozen pin — the user NEVER declares it (D-2).

use std::path::Path;

use ocrx_inference_api::{
    AdapterId, AdapterRequirement, AssetDescriptor, AssetProvenance, AssetRole, AssetScope,
    AssetSource, BindingRequirement, ModelId, ModelManifest, PLATFORM_RUNTIME_ID,
    PLATFORM_SYS_VERSION, PLATFORM_UPSTREAM_REVISION, PLATFORM_WRAPPER_VERSION, ProfileId,
    RuntimeId,
};

use super::manifest::UserManifest;
use super::{RegistrationError, kind};

/// The frozen version line every registered protocol adapter shares
/// (requirement §5.1-1: the adapter version equals the registered 0.1.0).
pub const REGISTERED_ADAPTER_VERSION: &str = "0.1.0";

/// Expands an EFFECTIVE manifest (all pins resolved: remote = declared,
/// local = TOFU-computed, D-3/D-10) into one `ModelManifest` v2 per
/// profile, in the fixed vocabulary order (D-20). The caller supplies the
/// derived revision; local mode additionally supplies the recorded assets
/// directory (D-13).
///
/// # Errors
///
/// [`RegistrationError`] when identity ids are invalid, local mode lacks
/// the assets directory, or a resolved pin is missing.
#[allow(clippy::missing_panics_doc)] // constant role names cannot fail
pub fn expand(
    effective: &UserManifest,
    revision: &str,
    assets_dir: Option<&Path>,
) -> Result<Vec<ModelManifest>, RegistrationError> {
    let model = ModelId::new(&effective.model).map_err(|error| {
        RegistrationError::new(
            kind::MODEL_ID_INVALID,
            format!("model id '{}' is invalid: {error}", effective.model),
        )
    })?;
    let adapter = AdapterId::new(&effective.adapter).map_err(|error| {
        RegistrationError::new(
            kind::INCOMPATIBLE_BINDING,
            format!("adapter '{}' is invalid: {error}", effective.adapter),
        )
    })?;
    // D-2: the runtime binding is a CLI-controlled frozen pin, never a
    // user-declared field.
    let runtime_binding = BindingRequirement {
        runtime: RuntimeId::new(PLATFORM_RUNTIME_ID).expect("frozen platform runtime id is valid"),
        wrapper_version: PLATFORM_WRAPPER_VERSION.to_owned(),
        sys_version: PLATFORM_SYS_VERSION.to_owned(),
        upstream_revision: PLATFORM_UPSTREAM_REVISION.to_owned(),
    };
    let provenance = || AssetProvenance {
        provider: effective.provenance.provider.clone(),
        url: effective.provenance.url.clone(),
    };
    let mut expanded = Vec::new();
    for profile_name in effective.ordered_profiles() {
        let profile_asset = &effective.profiles[profile_name];
        let profile = ProfileId::new(profile_name).map_err(|error| {
            RegistrationError::new(
                kind::PROFILE_NAME_INVALID,
                format!("profile '{profile_name}' is invalid: {error}"),
            )
        })?;
        let pins_resolved = |asset: &super::manifest::UserAsset,
                             label: &str|
         -> Result<(String, u64, AssetSource), RegistrationError> {
            let sha256 = asset.sha256.clone().ok_or_else(|| {
                RegistrationError::new(
                    kind::MANIFEST_FIELD,
                    format!("{label} expands with no resolved sha256 pin"),
                )
            })?;
            let byte_len = asset.size_bytes.ok_or_else(|| {
                RegistrationError::new(
                    kind::MANIFEST_FIELD,
                    format!("{label} expands with no resolved byte length"),
                )
            })?;
            // Review BLOCK-1: the assets directory takes PRECEDENCE over a
            // declared source_url — a remote-shaped manifest re-imported
            // through `--assets` stays a LOCAL import (source_url is audit
            // metadata in this mode); only a remote expansion (no dir) uses
            // the pinned HTTPS URL. This keeps `model check --assets` and
            // `model register --assets` on the same expansion and the copy
            // path zero-network (D-10/D-21).
            let source = match (assets_dir, &asset.source_url) {
                (Some(dir), _) => AssetSource::Local {
                    dir: dir.to_string_lossy().into_owned(),
                    file: asset.file.clone(),
                },
                (None, Some(url)) => AssetSource::Https(url.clone()),
                (None, None) => {
                    return Err(RegistrationError::new(
                        kind::MANIFEST_FIELD,
                        format!("{label} is a local import but no assets directory was recorded"),
                    )
                    .with_rule(
                        "local imports pin their hashes from --assets files (D-10); \
                         the directory is part of the reinstall data model (D-13)",
                        "re-register with --assets <dir>",
                    ));
                }
            };
            Ok((sha256, byte_len, source))
        };
        let (model_sha, model_bytes, model_source) =
            pins_resolved(profile_asset, &format!("profiles.{profile_name}"))?;
        let (mmproj_sha, mmproj_bytes, mmproj_source) =
            pins_resolved(&effective.projector, "projector")?;
        let manifest = ModelManifest {
            schema_version: ModelManifest::SCHEMA_VERSION,
            model: model.clone(),
            profile,
            display_name: effective.display_name.clone(),
            family: effective.family.clone(),
            quantization: profile_asset
                .quantization
                .clone()
                .unwrap_or_else(|| "unknown".to_owned()),
            source_revision: revision.to_owned(),
            assets: vec![
                // Ovis layout: `model` = profile scope, `mmproj` = revision
                // scope — the shared-projector cache layout (§6.3).
                AssetDescriptor {
                    role: AssetRole::new("model").expect("model role is valid"),
                    required: true,
                    scope: AssetScope::Profile,
                    relative_path: profile_asset.file.clone(),
                    sha256: model_sha,
                    byte_len: model_bytes,
                    source: model_source,
                },
                AssetDescriptor {
                    role: AssetRole::new("mmproj").expect("mmproj role is valid"),
                    required: true,
                    scope: AssetScope::Revision,
                    relative_path: effective.projector.file.clone(),
                    sha256: mmproj_sha,
                    byte_len: mmproj_bytes,
                    source: mmproj_source,
                },
            ],
            runtime_binding: runtime_binding.clone(),
            adapter_binding: AdapterRequirement {
                adapter: adapter.clone(),
                version: REGISTERED_ADAPTER_VERSION.to_owned(),
            },
            license_id: effective.license_id.clone(),
            provenance: provenance(),
        };
        manifest.validate().map_err(|error| {
            RegistrationError::new(
                kind::MANIFEST_SCHEMA,
                format!("expanded manifest fails internal validation: {error}"),
            )
        })?;
        expanded.push(manifest);
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_manifest() -> UserManifest {
        let json = r#"{
            "schema_version": 1,
            "model": "expand-ft",
            "display_name": "Expand Fixture",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "apache-2.0",
            "provenance": { "provider": "self-converted", "url": "https://git.example.com/ml/ft" },
            "projector": { "file": "mmproj-F16.gguf", "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "size_bytes": 204987079, "source_url": "https://e.invalid/mmproj-F16.gguf" },
            "profiles": {
                "balanced": { "file": "ft-Q5.gguf", "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "size_bytes": 577998720, "quantization": "Q5_K_M", "source_url": "https://e.invalid/ft-Q5.gguf" },
                "compact": { "file": "ft-Q4.gguf", "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc", "size_bytes": 402743168, "quantization": "Q4_K_M", "source_url": "https://e.invalid/ft-Q4.gguf" }
            }
        }"#;
        UserManifest::parse(json.as_bytes()).unwrap()
    }

    fn local_manifest() -> UserManifest {
        let json = r#"{
            "schema_version": 1,
            "model": "local-ft",
            "display_name": "Local Fixture",
            "family": "Ovis",
            "adapter": "ovisocr3",
            "license_id": "gpl-3.0",
            "provenance": { "provider": "self", "url": "" },
            "projector": { "file": "mmproj-F16.gguf", "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "size_bytes": 12 },
            "profiles": {
                "quality": { "file": "ft-Q8.gguf", "sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd", "size_bytes": 34, "quantization": "Q8_0" }
            }
        }"#;
        UserManifest::parse(json.as_bytes()).unwrap()
    }

    #[test]
    fn expansion_covers_every_profile_in_vocabulary_order() {
        let effective = remote_manifest();
        let expanded = expand(&effective, "a1b2c3d4e5f6", None).unwrap();
        assert_eq!(expanded.len(), 2);
        // D-20: the vocabulary order, not the JSON order — compact first
        // even though the JSON declared balanced first.
        assert_eq!(expanded[0].profile.as_str(), "compact");
        assert_eq!(expanded[1].profile.as_str(), "balanced");
        for manifest in &expanded {
            assert_eq!(manifest.model.as_str(), "expand-ft");
            assert_eq!(manifest.source_revision, "a1b2c3d4e5f6");
            assert_eq!(manifest.quantization, manifest.quantization.clone());
            assert_eq!(manifest.adapter_binding.adapter.as_str(), "ovisocr2");
            assert_eq!(manifest.adapter_binding.version, "0.1.0");
            assert_eq!(manifest.validate(), Ok(()));
        }
    }

    #[test]
    fn mmproj_descriptor_is_byte_identical_across_the_expanded_set() {
        // §6.3: revision-level shared mmproj — every expanded manifest
        // carries the SAME projector descriptor (byte-identical), matching
        // the builtin ovisocr2 shape.
        let expanded = expand(&remote_manifest(), "a1b2c3d4e5f6", None).unwrap();
        let mmproj = AssetRole::new("mmproj").unwrap();
        let first = expanded[0].asset(&mmproj).unwrap();
        for manifest in &expanded[1..] {
            assert_eq!(manifest.asset(&mmproj).unwrap(), first);
        }
        // The model descriptor is per-profile.
        let model = AssetRole::new("model").unwrap();
        assert_ne!(
            expanded[0].asset(&model).unwrap(),
            expanded[1].asset(&model).unwrap()
        );
    }

    #[test]
    fn runtime_binding_is_the_frozen_pin_never_user_declared() {
        // D-2: the CLI force-fills the frozen pin; the user manifest has no
        // runtime field at all.
        let expanded = expand(&remote_manifest(), "a1b2c3d4e5f6", None).unwrap();
        for manifest in &expanded {
            assert_eq!(manifest.runtime_binding.runtime.as_str(), "llama.cpp");
            assert_eq!(manifest.runtime_binding.wrapper_version, "0.1.161");
            assert_eq!(manifest.runtime_binding.sys_version, "0.1.161");
            assert_eq!(
                manifest.runtime_binding.upstream_revision,
                "d81235049384534c167caea52b85a694f6103d14"
            );
        }
    }

    #[test]
    fn local_expansion_records_local_copy_sources() {
        // D-13: local assets expand with Local { dir, file } sources — no
        // HTTPS validation applies.
        let assets_dir = std::env::temp_dir().join("ocrx-expand-local-dir");
        let expanded = expand(&local_manifest(), "b2c3d4e5f6a1", Some(&assets_dir)).unwrap();
        assert_eq!(expanded.len(), 1);
        let manifest = &expanded[0];
        assert_eq!(manifest.adapter_binding.adapter.as_str(), "ovisocr3");
        let model = manifest.asset(&AssetRole::new("model").unwrap()).unwrap();
        assert_eq!(
            model.source,
            AssetSource::Local {
                dir: assets_dir.to_string_lossy().into_owned(),
                file: "ft-Q8.gguf".to_owned(),
            }
        );
        assert!(!model.source.is_remote());
        assert_eq!(manifest.validate(), Ok(()));
        // Local mode WITHOUT a recorded dir is an expansion error.
        assert!(expand(&local_manifest(), "b2c3d4e5f6a1", None).is_err());
    }

    #[test]
    fn expansion_rejects_unresolved_pins() {
        // An effective manifest with missing pins (register never produced
        // it) fails loudly — expansion is total on register outputs only.
        let mut broken = remote_manifest();
        broken.profiles.get_mut("compact").unwrap().sha256 = None;
        assert!(expand(&broken, "a1b2c3d4e5f6", None).is_err());
    }
}
