//! The frozen PaddleOCR-VL-1.8 profile (spike 2026-12-08 freeze table,
//! `spike/vl18-load/out/spike-report.md`).
//!
//! Every value here was verified against the official upstream repo
//! (PaddlePaddle/PaddleOCR-VL-1.8-GGUF at the frozen revision) and
//! re-verified locally after download: revision, per-asset SHA-256 values,
//! and byte sizes. The profile set is a single `quality` rung (D-7 variable
//! profile set): the official GGUF repo publishes exactly one BF16
//! quantization with the matching projector.
//!
//! The load path was spike-proven on the frozen wrapper/sys/upstream
//! (llama.cpp 0.1.161 ships native `paddleocr` LLM + mtmm projector
//! support; the Rust probe loaded and generated on this exact pair), so
//! the runtime pins mirror the Ovis family unchanged.

use ocrx_inference_api::{
    AdapterId, AdapterRequirement, AssetDescriptor, AssetProvenance, AssetRole, AssetScope,
    AssetSource, BindingRequirement, InferenceError, ModelId, ModelManifest, ProfileId, RuntimeId,
};

/// Frozen official revision (PaddlePaddle/PaddleOCR-VL-1.8-GGUF).
pub const PADDLEOCRVL_REVISION: &str = "160d75aebaf1c56c6bd3b8b195e14d2a2b9b52a2";

/// Revision-scope projector (mmproj): hash, size, and file name.
pub const PADDLEOCRVL_MMPROJ_SHA256: &str =
    "7562bdda11508e21e988791409a01b2e65a7e7dd97d8ecd5baec475ec76ab567";
pub const PADDLEOCRVL_MMPROJ_BYTES: u64 = 881_770_560;
pub const PADDLEOCRVL_MMPROJ_FILE: &str = "PaddleOCR-VL-1.8-GGUF-mmproj.gguf";

/// Runtime binding: identical pins to the Ovis family — the spike proved
/// the frozen wrapper/sys/upstream loads and generates for PaddleOCR-VL-1.8
/// (spike S1/S2 GO), so the llama.cpp pin stays.
pub const PADDLEOCRVL_RUNTIME_ID: &str = "llama.cpp";
pub const PADDLEOCRVL_WRAPPER_VERSION: &str = "0.1.161";
pub const PADDLEOCRVL_SYS_VERSION: &str = "0.1.161";
pub const PADDLEOCRVL_UPSTREAM_REVISION: &str = "d81235049384534c167caea52b85a694f6103d14";

/// Adapter binding (mirrors the `ocrx-paddleocrvl` crate identity).
pub const PADDLEOCRVL_ADAPTER_ID: &str = "paddleocr-vl";
pub const PADDLEOCRVL_ADAPTER_VERSION: &str = "0.1.0";

/// Display metadata shared by the profile.
pub const PADDLEOCRVL_DISPLAY_NAME: &str = "PaddleOCR-VL";
pub const PADDLEOCRVL_FAMILY: &str = "PaddleOCR-VL";

/// License + provenance (audit metadata).
pub const PADDLEOCRVL_LICENSE_ID: &str = "apache-2.0";
pub const PADDLEOCRVL_PROVIDER: &str = "huggingface";
pub const PADDLEOCRVL_PROVENANCE_URL: &str =
    "https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.8-GGUF";

/// The actual available profile set in declaration order (D-7 variable
/// profile set: one official BF16 conversion).
pub const PADDLEOCRVL_PROFILES: [&str; 1] = ["quality"];

/// Per-profile pinned model asset (file name, sha256, byte size,
/// quantization).
pub struct PaddleProfileAsset {
    pub profile: &'static str,
    pub file: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
    pub quantization: &'static str,
}

/// Frozen per-profile model assets (spike freeze table, verbatim).
pub const PADDLEOCRVL_MODEL_ASSETS: [PaddleProfileAsset; 1] = [PaddleProfileAsset {
    profile: "quality",
    file: "PaddleOCR-VL-1.8-GGUF.gguf",
    sha256: "01583c92c074f87c87b6b79f40097848fdc79c752eb312dd77dfed4af61414ac",
    bytes: 935_768_736,
    quantization: "BF16",
}];

/// The pinned official URL base (model files resolve under it).
#[must_use]
pub fn paddleocrvl_url_base() -> String {
    format!(
        "https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.8-GGUF/resolve/{PADDLEOCRVL_REVISION}"
    )
}

/// Builds the v2 manifest for one concrete PaddleOCR-VL profile.
///
/// # Errors
///
/// Returns [`InferenceError::UnsupportedProfile`] for a profile outside the
/// frozen available set.
pub fn paddleocrvl_manifest(profile: &str) -> Result<ModelManifest, InferenceError> {
    let asset = PADDLEOCRVL_MODEL_ASSETS
        .iter()
        .find(|asset| asset.profile == profile)
        .ok_or_else(|| InferenceError::UnsupportedProfile(profile.to_owned()))?;
    let base = paddleocrvl_url_base();
    let assets = vec![
        AssetDescriptor {
            role: AssetRole::new("model")
                .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
            required: true,
            scope: AssetScope::Profile,
            relative_path: "model.gguf".to_owned(),
            sha256: asset.sha256.to_owned(),
            byte_len: asset.bytes,
            source: AssetSource::Https(format!("{base}/{}", asset.file)),
        },
        AssetDescriptor {
            role: AssetRole::new("mmproj")
                .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
            required: true,
            scope: AssetScope::Revision,
            relative_path: "mmproj.gguf".to_owned(),
            sha256: PADDLEOCRVL_MMPROJ_SHA256.to_owned(),
            byte_len: PADDLEOCRVL_MMPROJ_BYTES,
            source: AssetSource::Https(format!("{base}/{PADDLEOCRVL_MMPROJ_FILE}")),
        },
    ];
    let manifest = ModelManifest {
        schema_version: ModelManifest::SCHEMA_VERSION,
        model: ModelId::new("paddleocr-vl")
            .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
        profile: ProfileId::new(profile)
            .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
        display_name: PADDLEOCRVL_DISPLAY_NAME.to_owned(),
        family: PADDLEOCRVL_FAMILY.to_owned(),
        quantization: asset.quantization.to_owned(),
        source_revision: PADDLEOCRVL_REVISION.to_owned(),
        assets,
        runtime_binding: BindingRequirement {
            runtime: RuntimeId::new(PADDLEOCRVL_RUNTIME_ID)
                .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
            wrapper_version: PADDLEOCRVL_WRAPPER_VERSION.to_owned(),
            sys_version: PADDLEOCRVL_SYS_VERSION.to_owned(),
            upstream_revision: PADDLEOCRVL_UPSTREAM_REVISION.to_owned(),
        },
        adapter_binding: AdapterRequirement {
            adapter: AdapterId::new(PADDLEOCRVL_ADAPTER_ID)
                .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?,
            version: PADDLEOCRVL_ADAPTER_VERSION.to_owned(),
        },
        license_id: PADDLEOCRVL_LICENSE_ID.to_owned(),
        provenance: AssetProvenance {
            provider: PADDLEOCRVL_PROVIDER.to_owned(),
            url: PADDLEOCRVL_PROVENANCE_URL.to_owned(),
        },
    };
    manifest
        .validate()
        .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_available_profile_validates_with_frozen_metadata() {
        for expected in &PADDLEOCRVL_MODEL_ASSETS {
            let manifest = paddleocrvl_manifest(expected.profile).unwrap();
            assert_eq!(manifest.validate(), Ok(()));
            assert_eq!(manifest.model.as_str(), "paddleocr-vl");
            assert_eq!(manifest.source_revision, PADDLEOCRVL_REVISION);
            assert_eq!(manifest.display_name, "PaddleOCR-VL");
            assert_eq!(manifest.family, "PaddleOCR-VL");
            assert_eq!(manifest.quantization, expected.quantization);
            assert_eq!(manifest.assets.len(), 2);
            let model = manifest.asset(&AssetRole::new("model").unwrap()).unwrap();
            assert_eq!(model.sha256, expected.sha256);
            assert_eq!(model.byte_len, expected.bytes);
            assert_eq!(model.scope, AssetScope::Profile);
            assert_eq!(model.relative_path, "model.gguf");
            assert!(
                model
                    .source
                    .as_https_url()
                    .is_some_and(|url| url.ends_with(expected.file))
            );
            let mmproj = manifest.asset(&AssetRole::new("mmproj").unwrap()).unwrap();
            assert_eq!(mmproj.sha256, PADDLEOCRVL_MMPROJ_SHA256);
            assert_eq!(mmproj.byte_len, PADDLEOCRVL_MMPROJ_BYTES);
            assert_eq!(mmproj.scope, AssetScope::Revision);
            assert_eq!(
                mmproj.source.as_https_url().unwrap(),
                format!("{}/{}", paddleocrvl_url_base(), PADDLEOCRVL_MMPROJ_FILE)
            );
            // Spike GO branch: the runtime pin stays frozen at 0.1.161.
            assert_eq!(manifest.runtime_binding.runtime.as_str(), "llama.cpp");
            assert_eq!(manifest.runtime_binding.wrapper_version, "0.1.161");
            assert_eq!(manifest.runtime_binding.sys_version, "0.1.161");
            assert_eq!(
                manifest.runtime_binding.upstream_revision,
                "d81235049384534c167caea52b85a694f6103d14"
            );
            assert_eq!(manifest.adapter_binding.adapter.as_str(), "paddleocr-vl");
            assert_eq!(manifest.adapter_binding.version, "0.1.0");
            assert_eq!(manifest.license_id, "apache-2.0");
            assert_eq!(
                manifest.provenance.url,
                "https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.8-GGUF"
            );
        }
    }

    #[test]
    fn profile_set_is_the_actual_available_subset() {
        // D-7: the declared set equals the spike freeze table's usable
        // subset — one rung, declaration order = ascending size.
        assert_eq!(PADDLEOCRVL_PROFILES, ["quality"]);
        assert_eq!(PADDLEOCRVL_MODEL_ASSETS.len(), PADDLEOCRVL_PROFILES.len());
        for (profile, asset) in PADDLEOCRVL_PROFILES.iter().zip(&PADDLEOCRVL_MODEL_ASSETS) {
            assert_eq!(profile, &asset.profile);
        }
    }

    #[test]
    fn unknown_profile_is_rejected_without_network() {
        assert!(matches!(
            paddleocrvl_manifest("compact"),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        assert!(matches!(
            paddleocrvl_manifest("experimental"),
            Err(InferenceError::UnsupportedProfile(_))
        ));
    }

    #[test]
    fn mmproj_source_url_is_shared_across_profiles() {
        // Single-rung set: the shared-projector semantics still hold — every
        // profile manifest resolves the same revision-scope mmproj URL.
        for profile in PADDLEOCRVL_PROFILES {
            let manifest = paddleocrvl_manifest(profile).unwrap();
            let mmproj = manifest.asset(&AssetRole::new("mmproj").unwrap()).unwrap();
            assert_eq!(
                mmproj.source.as_https_url().unwrap(),
                format!("{}/{}", paddleocrvl_url_base(), PADDLEOCRVL_MMPROJ_FILE)
            );
        }
    }
}
