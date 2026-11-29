//! C2 machine-readable install plan (dsh-plugin-v0.1 plan stage 2, D-4).
//!
//! `model recommend --report json` resolves one (model, profile) pair —
//! explicit `--model` keeps the per-model memory-ladder recommendation; the
//! no-flag face reports the SAME pair the scan's implicit default would
//! resolve — and derives the download plan from the frozen catalog + cache
//! layout. `target_dir` is the REVISION directory (the shared mmproj lives
//! one level above the profile dir; only the revision root covers both
//! sides, requirement §13-C2). The plugin must never hardcode this table.

use std::path::{Path, PathBuf};

use ocrx_inference_api::{InferenceError, ModelId};

use crate::verify;

/// One planned download asset (manifest order).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InstallPlanAsset {
    pub role: String,
    pub path: PathBuf,
    /// Shared builtin/custom field (requirement D-21, review RBLK-3):
    /// NOT a new key — the builtin plan keeps it in place.
    pub size_bytes: u64,
    /// D-21 mode-aware source shape (custom plans only): `{kind:"https",
    /// url}` | `{kind:"local", dir, file}` — the plugin reads `source.kind`
    /// with zero heuristics (SS13.4). Omitted for builtin plans (G2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PlanAssetSource>,
    /// D-9 (custom plans only): the pinned digest. Omitted for builtins.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// D-21 source shape (serialize-only DTO).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanAssetSource {
    Https { url: String },
    Local { dir: String, file: String },
}

/// Machine-readable install plan, schema_version 1 (plan D-4). Serialized by
/// the CLI face; the DSH plugin consumes the JSON verbatim.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InstallPlan {
    pub schema_version: u32,
    pub action: &'static str,
    pub model: String,
    pub profile: String,
    pub default_model: String,
    pub revision: String,
    pub size_bytes: u64,
    /// The REVISION directory (`<root>/ocrx/models/<model>/<rev>`).
    pub target_dir: PathBuf,
    pub assets: Vec<InstallPlanAsset>,
    pub installed: bool,
    pub cache_root: PathBuf,
    /// D-9 conditional-additive (custom plans only). `None` = builtin, and
    /// ALL additive keys below stay omitted so the builtin plan JSON stays
    /// byte-identical (G2, review BLOCK-4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance_url: Option<String>,
}

/// Inputs for [`InstallPlan::resolve`].
pub struct PlanRequest<'a> {
    pub model: &'a ModelId,
    /// System physical RAM in GiB (the profile ladder input, same as
    /// `model recommend`).
    pub memory_gb: u64,
    /// The CLI frozen default model spelling (main.rs `DEFAULT_MODEL`); the
    /// plugin uses it for the "only profile explicit" bootstrap combination.
    pub default_model: &'a str,
    pub cache_root: &'a Path,
    /// Explicit profile override (the implicit-default recommend face passes
    /// the D-50 resolved pair so the plan matches the text face exactly).
    /// `None` resolves through the per-model memory ladder.
    pub profile: Option<&'a ocrx_inference_api::ProfileId>,
}

impl InstallPlan {
    /// Resolves the plan for one model via the frozen memory ladder.
    ///
    /// # Errors
    ///
    /// Unknown model, memory below the profile floor, or cache-layout
    /// rejection.
    pub fn resolve(request: PlanRequest<'_>) -> Result<Self, InferenceError> {
        // Layered (custom-ocr-model requirement §10.1): builtin catalog ⊕
        // user registry. Custom `auto` rides the fixed-vocabulary order
        // (D-20), builtin keeps the frozen memory ladder.
        let profile = match request.profile {
            Some(explicit) => explicit.clone(),
            None => crate::catalog::layered_resolve_profile(
                request.cache_root,
                request.model,
                "auto",
                request.memory_gb,
            )?,
        };
        let manifest =
            crate::catalog::layered_manifest(request.cache_root, request.model, &profile)?;
        let is_custom = !crate::catalog::is_builtin(request.model);
        let mut assets = Vec::new();
        let mut size_bytes = 0_u64;
        for asset in &manifest.assets {
            let path = crate::cache::asset_cache_path(request.cache_root, &manifest, &asset.role)?;
            size_bytes = size_bytes.saturating_add(asset.byte_len);
            let source = is_custom.then(|| match &asset.source {
                ocrx_inference_api::AssetSource::Https(url) => {
                    PlanAssetSource::Https { url: url.clone() }
                }
                ocrx_inference_api::AssetSource::Local { dir, file } => PlanAssetSource::Local {
                    dir: dir.clone(),
                    file: file.clone(),
                },
            });
            let sha256 = is_custom.then(|| asset.sha256.clone());
            assets.push(InstallPlanAsset {
                role: asset.role.as_str().to_owned(),
                path,
                size_bytes: asset.byte_len,
                source,
                sha256,
            });
        }
        // `installed` uses the same size+sha256 face as install's idempotent
        // short circuit (verify_content), so the plan and the installer can
        // never disagree about readiness.
        let installed = verify::verify_content(request.cache_root, &manifest).is_ok();
        let revision_dir = request
            .cache_root
            .join("ocrx")
            .join("models")
            .join(manifest.model.as_str())
            .join(&manifest.source_revision);
        Ok(Self {
            schema_version: 1,
            action: "recommend",
            model: manifest.model.as_str().to_owned(),
            profile: manifest.profile.as_str().to_owned(),
            default_model: request.default_model.to_owned(),
            revision: manifest.source_revision.clone(),
            size_bytes,
            target_dir: revision_dir,
            assets,
            installed,
            cache_root: request.cache_root.to_path_buf(),
            origin: is_custom.then_some("custom"),
            license_id: is_custom.then(|| manifest.license_id.clone()),
            provenance_url: is_custom.then(|| manifest.provenance.url.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::ProfileId;

    fn plan_for(model: &str, memory_gb: u64, cache_root: &Path) -> InstallPlan {
        InstallPlan::resolve(PlanRequest {
            model: &ModelId::new(model).unwrap(),
            memory_gb,
            default_model: "ovisocr3",
            cache_root,
            profile: None,
        })
        .unwrap()
    }

    #[test]
    fn ovisocr3_quality_plan_covers_both_sides_of_the_revision_layout() {
        // Plan §6 阶段 2: ovisocr3 only has the quality rung; the frozen byte
        // totals are 811,843,712 (model) + 204,987,136 (mmproj), and
        // target_dir is the REVISION directory so the mmproj side (~205 MB)
        // is never dropped from the consent surface.
        let root = std::env::temp_dir().join(format!("ocrx-plan-o3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plan = plan_for("ovisocr3", 32, &root);
        assert_eq!(plan.schema_version, 1);
        assert_eq!(plan.action, "recommend");
        assert_eq!(plan.model, "ovisocr3");
        assert_eq!(plan.profile, "quality");
        assert_eq!(plan.default_model, "ovisocr3");
        assert_eq!(plan.revision, crate::builtin::ovisocr3::OVISOCR3_REVISION);
        assert_eq!(plan.size_bytes, 811_843_712 + 204_987_136);
        assert_eq!(
            plan.target_dir,
            root.join("ocrx")
                .join("models")
                .join("ovisocr3")
                .join(crate::builtin::ovisocr3::OVISOCR3_REVISION)
        );
        assert_eq!(plan.assets.len(), 2);
        let model_asset = plan.assets.iter().find(|a| a.role == "model").unwrap();
        assert_eq!(model_asset.size_bytes, 811_843_712);
        assert_eq!(
            model_asset.path,
            plan.target_dir.join("quality").join("model.gguf"),
            "the model asset lives inside the profile dir under the revision root"
        );
        let mmproj_asset = plan.assets.iter().find(|a| a.role == "mmproj").unwrap();
        assert_eq!(mmproj_asset.size_bytes, 204_987_136);
        assert_eq!(
            mmproj_asset.path,
            plan.target_dir.join("mmproj.gguf"),
            "the shared projector lives directly in the revision dir"
        );
        assert!(!plan.installed, "empty cache: nothing installed");
        assert_eq!(plan.cache_root, root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ovisocr2_plan_follows_the_memory_ladder_and_reports_default_model() {
        let root = std::env::temp_dir().join(format!("ocrx-plan-o2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let balanced = plan_for("ovisocr2", 16, &root);
        assert_eq!(balanced.profile, "balanced");
        assert_eq!(balanced.default_model, "ovisocr3", "the CLI frozen default");
        let compact = plan_for("ovisocr2", 8, &root);
        assert_eq!(compact.profile, "compact");
        // Both profile rungs live in the SAME revision (the shared mmproj is
        // revision-scoped), so target_dir is identical — the profile-scoped
        // model asset path is what differs.
        assert_eq!(balanced.target_dir, compact.target_dir);
        assert_ne!(
            balanced
                .assets
                .iter()
                .find(|a| a.role == "model")
                .unwrap()
                .path,
            compact
                .assets
                .iter()
                .find(|a| a.role == "model")
                .unwrap()
                .path
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn installed_flag_rides_the_same_verify_content_face_as_install() {
        // The builtin manifests pin real asset hashes, so a full installed=true
        // fixture is not forgeable here; the contract under test is the
        // WIRING: plan.installed must equal install's idempotency face
        // (verify_content) for the same cache state — empty and wrong-bytes
        // legs both stay false and never diverge from the direct call.
        let root = std::env::temp_dir().join(format!("ocrx-plan-inst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plan = plan_for("ovisocr2", 8, &root);
        let manifest = crate::builtin::ovisocr2::ovisocr2_manifest("compact").unwrap();
        assert_eq!(
            plan.installed,
            verify::verify_content(&root, &manifest).is_ok()
        );
        for asset in &manifest.assets {
            let path = crate::cache::asset_cache_path(&root, &manifest, &asset.role).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"placeholder-wrong-bytes").unwrap();
        }
        let wrong = plan_for("ovisocr2", 8, &root);
        assert!(
            !wrong.installed,
            "wrong bytes must not count as installed (sha256 face)"
        );
        assert_eq!(
            wrong.installed,
            verify::verify_content(&root, &manifest).is_ok()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_below_the_floor_is_an_error_not_a_panicked_plan() {
        let root = std::env::temp_dir().join(format!("ocrx-plan-floor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let error = InstallPlan::resolve(PlanRequest {
            model: &ModelId::new("ovisocr3").unwrap(),
            memory_gb: 4,
            default_model: "ovisocr3",
            profile: None,
            cache_root: &root,
        })
        .unwrap_err();
        assert!(matches!(error, InferenceError::UnsupportedProfile(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_profile_override_plans_the_requested_manifest_not_the_ladder() {
        // BLOCK-7: `model recommend --report json <profile>` must plan the
        // REQUESTED rung - a non-ladder profile (32 GiB ladder = quality,
        // request = compact) gets compact's exact manifest bytes, so the
        // consent copy carries the real size for the requested target.
        let root = std::env::temp_dir().join(format!("ocrx-plan-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ladder = plan_for("ovisocr2", 32, &root);
        assert_eq!(ladder.profile, "quality", "ladder face at 32 GiB");
        let pinned = InstallPlan::resolve(PlanRequest {
            model: &ModelId::new("ovisocr2").unwrap(),
            memory_gb: 32,
            default_model: "ovisocr3",
            cache_root: &root,
            profile: Some(&ProfileId::new("compact").unwrap()),
        })
        .unwrap();
        assert_eq!(pinned.profile, "compact");
        assert_ne!(pinned.profile, ladder.profile);
        let manifest = crate::builtin::ovisocr2::ovisocr2_manifest("compact").unwrap();
        let expected: u64 = manifest.assets.iter().map(|asset| asset.byte_len).sum();
        assert_eq!(pinned.size_bytes, expected);
        assert_ne!(
            pinned.size_bytes, ladder.size_bytes,
            "non-ladder rung differs"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn custom_entry(root: &std::path::Path, model: &str, local: bool) {
        let entry = crate::custom::registry::test_support::entry(
            model,
            "ovisocr2",
            &[("balanced", "Q5_K_M")],
            if local {
                Some(root.to_str().unwrap())
            } else {
                None
            },
        );
        crate::custom::registry::CustomRegistry::new(root)
            .write(&entry)
            .unwrap();
    }

    #[test]
    fn builtin_plan_keeps_zero_new_keys_byte_identically() {
        // V9/G2 paired discriminator (review BLOCK-4): the builtin plan JSON
        // has NO additive keys — origin/license_id/source/sha256 absent.
        let root = std::env::temp_dir().join(format!("ocrx-plan-bi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plan = plan_for("ovisocr3", 32, &root);
        let json = serde_json::to_string(&plan).unwrap();
        assert!(!json.contains("\"origin\""), "{json}");
        assert!(!json.contains("\"license_id\""), "{json}");
        assert!(!json.contains("\"provenance_url\""), "{json}");
        assert!(!json.contains("\"source\""), "{json}");
        assert!(!json.contains("\"sha256\""), "{json}");
        assert!(json.contains("\"size_bytes\""), "shared field stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_remote_plan_carries_the_mode_aware_source_faces() {
        // V9 custom-remote shape: origin + license_id + provenance_url +
        // per-asset {kind:"https", url} + sha256.
        let root = std::env::temp_dir().join(format!("ocrx-plan-cr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        custom_entry(&root, "plan-remote-ft", false);
        let plan = InstallPlan::resolve(PlanRequest {
            model: &ModelId::new("plan-remote-ft").unwrap(),
            memory_gb: 32,
            default_model: "ovisocr3",
            cache_root: &root,
            profile: Some(&ProfileId::new("balanced").unwrap()),
        })
        .unwrap();
        assert_eq!(plan.origin, Some("custom"));
        assert_eq!(plan.license_id.as_deref(), Some("apache-2.0"));
        for asset in &plan.assets {
            let source = asset.source.as_ref().expect("custom plans carry sources");
            match source {
                PlanAssetSource::Https { url } => {
                    assert!(url.starts_with("https://e.invalid/"), "{url}")
                }
                PlanAssetSource::Local { .. } => panic!("remote plan has local sources"),
            }
            assert_eq!(asset.sha256.as_deref().map(str::len), Some(64));
        }
        let json = serde_json::to_string(&plan).unwrap();
        assert!(json.contains("\"kind\":\"https\""), "{json}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::case_sensitive_file_extension_comparisons)] // D-15 pins lowercase .gguf
    fn custom_local_plan_carries_local_copy_sources_and_no_fake_urls() {
        // V9 custom-local shape (review RBLK-3): {kind:"local", dir, file};
        // the legacy url face is EMPTY (no pseudo-URL), zero network.
        let root = std::env::temp_dir().join(format!("ocrx-plan-cl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        custom_entry(&root, "plan-local-ft", true);
        let plan = InstallPlan::resolve(PlanRequest {
            model: &ModelId::new("plan-local-ft").unwrap(),
            memory_gb: 32,
            default_model: "ovisocr3",
            cache_root: &root,
            profile: Some(&ProfileId::new("balanced").unwrap()),
        })
        .unwrap();
        for asset in &plan.assets {
            match asset.source.as_ref().expect("local sources") {
                PlanAssetSource::Local { dir, file } => {
                    assert!(!dir.is_empty() && file.ends_with(".gguf"));
                }
                PlanAssetSource::Https { .. } => panic!("local plan has https sources"),
            }
        }
        // No pseudo-URLs: the legacy url face lives on the manager trait
        // item (empty for local) — here the source shape IS the truth.
        assert!(
            plan.assets
                .iter()
                .all(|asset| matches!(asset.source, Some(PlanAssetSource::Local { .. })))
        );
        let json = serde_json::to_string(&plan).unwrap();
        assert!(json.contains("\"kind\":\"local\""), "{json}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_profiles_never_escape_the_catalog() {
        // The implicit-default plan face and `ProfileId` spelling agree.
        let root = std::env::temp_dir().join(format!("ocrx-plan-prof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plan = plan_for("ovisocr2", 32, &root);
        ProfileId::new(&plan.profile).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
