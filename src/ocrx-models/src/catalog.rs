//! Static model catalog (plan §5.1/§5.6): list, info, and resolve.
//!
//! The catalog only registers compiled-in manifest data. There is no dynamic
//! registration, no directory scanning, and no plugin loading (plan §2.2).

use std::path::Path;

use ocrx_inference_api::{InferenceError, ModelId, ModelManifest, ProfileId};

use crate::builtin::ovisocr2::{self, OVISOCR2_PROFILES};
use crate::builtin::ovisocr3::{self, OVISOCR3_PROFILES};
use crate::builtin::paddleocr_vl::{self, PADDLEOCRVL_PROFILES};
use crate::custom::expand;
use crate::custom::registry::CustomRegistry;

/// Whether the id resolves from the compiled-in builtin catalog. The user
/// registry (custom layer) is EVERYTHING else — the id syntax is validated
/// upstream (§6.2), not here.
#[must_use]
pub fn is_builtin(model: &ModelId) -> bool {
    matches!(model.as_str(), "ovisocr2" | "ovisocr3" | "paddleocr-vl")
}

/// The layered profile list for one model: builtin ⊕ user registry (D-11:
/// custom profiles ride the fixed vocabulary order, D-20).
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`] for ids in neither layer.
///
/// # Panics
///
/// Never: the frozen builtin profiles are compile-time constants; custom
/// vocabulary profiles are validated at registration.
pub fn layered_profiles(
    cache_root: &Path,
    model: &ModelId,
) -> Result<Vec<ProfileId>, InferenceError> {
    if is_builtin(model) {
        return ModelCatalogV2::builtin().profiles(model);
    }
    let entry = CustomRegistry::new(cache_root)
        .get(model.as_str())
        .ok_or_else(|| InferenceError::UnsupportedModel(model.to_string()))?;
    Ok(entry
        .effective_manifest
        .ordered_profiles()
        .into_iter()
        .map(|name| ProfileId::new(name).expect("vocabulary profile is valid"))
        .collect())
}

/// The layered manifest resolution for one (model, profile): builtin
/// manifests come from the frozen catalog; custom manifests are expanded
/// from the registry entry (§6.3) with the recorded assets dir (D-13).
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`] / [`InferenceError::UnsupportedProfile`].
///
/// # Panics
///
/// Never: expansion validates its own output before returning.
pub fn layered_manifest(
    cache_root: &Path,
    model: &ModelId,
    profile: &ProfileId,
) -> Result<ModelManifest, InferenceError> {
    if is_builtin(model) {
        return ModelCatalogV2::builtin().manifest(model, profile);
    }
    let entry = CustomRegistry::new(cache_root)
        .get(model.as_str())
        .ok_or_else(|| InferenceError::UnsupportedModel(model.to_string()))?;
    let assets_dir = entry.source_assets_dir.as_deref().map(Path::new);
    let expanded = expand::expand(&entry.effective_manifest, &entry.revision, assets_dir)
        .map_err(|error| InferenceError::InvalidManifest(error.to_string()))?;
    expanded
        .into_iter()
        .find(|manifest| manifest.profile == *profile)
        .ok_or_else(|| InferenceError::UnsupportedProfile(profile.to_string()))
}

/// The adapter id a model's execution semantics derive from (D-6/D-16):
/// builtin manifests report their own adapter binding (no hardcoded
/// coincidence); custom models read the registry entry's declared adapter.
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`] for ids in neither layer.
///
/// # Panics
///
/// Never: builtin models always declare profiles.
pub fn layered_adapter(cache_root: &Path, model: &ModelId) -> Result<String, InferenceError> {
    if is_builtin(model) {
        let builtin = ModelCatalogV2::builtin();
        let profiles = builtin.profiles(model)?;
        let manifest = builtin.manifest(
            model,
            profiles.first().expect("builtin models have profiles"),
        )?;
        return Ok(manifest.adapter_binding.adapter.as_str().to_owned());
    }
    CustomRegistry::new(cache_root)
        .get(model.as_str())
        .map(|entry| entry.effective_manifest.adapter)
        .ok_or_else(|| InferenceError::UnsupportedModel(model.to_string()))
}

/// The layered profile selection: builtin keeps the frozen memory ladder;
/// custom `auto` resolves to the first DECLARED entry of the fixed
/// vocabulary (D-20, never the JSON order, never the memory ladder) with
/// the <6 GiB floor error unchanged (§7.4).
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`], the memory floor, or
/// [`InferenceError::UnsupportedProfile`].
///
/// # Panics
///
/// Never: registered custom models always declare 1-4 profiles.
pub fn layered_resolve_profile(
    cache_root: &Path,
    model: &ModelId,
    requested: &str,
    memory_gb: u64,
) -> Result<ProfileId, InferenceError> {
    if is_builtin(model) {
        return ModelCatalogV2::builtin().resolve_profile(model, requested, memory_gb);
    }
    let profiles = layered_profiles(cache_root, model)?;
    if requested == "auto" {
        if memory_gb < 6 {
            return Err(InferenceError::UnsupportedProfile(format!(
                "memory below the 6 GiB profile floor ({memory_gb} GiB)"
            )));
        }
        return Ok(profiles
            .first()
            .expect("registered custom models declare 1-4 profiles")
            .clone());
    }
    if profiles.iter().any(|profile| profile.as_str() == requested) {
        return Ok(ProfileId::new(requested).expect("checked profile id is valid"));
    }
    Err(InferenceError::UnsupportedProfile(requested.to_owned()))
}

/// Static registry of the built-in manifests.
#[derive(Debug, Clone, Default)]
pub struct ModelCatalogV2;

impl ModelCatalogV2 {
    #[must_use]
    pub fn builtin() -> Self {
        Self
    }

    /// The frozen per-model profile sets in declaration order (ascending
    /// size; D-7 variable profile sets — each model declares its actual
    /// available subset).
    fn profile_names(model: &ModelId) -> Result<&'static [&'static str], InferenceError> {
        match model.as_str() {
            "ovisocr2" => Ok(&OVISOCR2_PROFILES),
            "ovisocr3" => Ok(&OVISOCR3_PROFILES),
            "paddleocr-vl" => Ok(&PADDLEOCRVL_PROFILES),
            _ => Err(InferenceError::UnsupportedModel(model.to_string())),
        }
    }

    /// Lists registered model ids in declaration order (`ovisocr2`,
    /// `ovisocr3`, then `paddleocr-vl`).
    ///
    /// # Panics
    ///
    /// Never: the built-in ids are compile-time fixed and validated by tests.
    #[must_use]
    pub fn list(&self) -> Vec<ModelId> {
        vec![
            ModelId::new("ovisocr2").expect("built-in model id is valid"),
            ModelId::new("ovisocr3").expect("built-in model id is valid"),
            ModelId::new("paddleocr-vl").expect("built-in model id is valid"),
        ]
    }

    /// Lists the frozen profile ids of a registered model.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::UnsupportedModel`] for unregistered models.
    ///
    /// # Panics
    ///
    /// Never: built-in profile ids are compile-time fixed and validated by tests.
    pub fn profiles(&self, model: &ModelId) -> Result<Vec<ProfileId>, InferenceError> {
        Ok(Self::profile_names(model)?
            .iter()
            .map(|profile| ProfileId::new(*profile).expect("built-in profile id is valid"))
            .collect())
    }

    /// Resolves the built-in manifest for one concrete profile.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::UnsupportedModel`] / [`InferenceError::UnsupportedProfile`].
    pub fn manifest(
        &self,
        model: &ModelId,
        profile: &ProfileId,
    ) -> Result<ModelManifest, InferenceError> {
        match model.as_str() {
            "ovisocr2" => ovisocr2::ovisocr2_manifest(profile.as_str()),
            "ovisocr3" => ovisocr3::ovisocr3_manifest(profile.as_str()),
            "paddleocr-vl" => paddleocr_vl::paddleocrvl_manifest(profile.as_str()),
            _ => Err(InferenceError::UnsupportedModel(model.to_string())),
        }
    }

    /// Resolves `auto` to a concrete profile via the frozen memory
    /// recommendation rule (plan §2.3). The same rule backs prepare's actual
    /// resolution (same input → same output; memory may drift between the
    /// two resolutions, which the final comparison closes, RBLK-6).
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::UnsupportedModel`], the memory floor error,
    /// or the no-passing-profile error.
    ///
    /// # Panics
    ///
    /// Never: built-in and checked profile ids are compile-time constants.
    pub fn resolve_profile(
        &self,
        model: &ModelId,
        requested: &str,
        memory_gb: u64,
    ) -> Result<ProfileId, InferenceError> {
        let profiles = Self::profile_names(model)?;
        if requested == "auto" {
            crate::recommend::recommend_profile(profiles, memory_gb)
        } else {
            if !profiles.contains(&requested) {
                return Err(InferenceError::UnsupportedProfile(requested.to_owned()));
            }
            Ok(ProfileId::new(requested).expect("checked profile id is valid"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lists_all_models_in_declaration_order_with_frozen_profiles() {
        let catalog = ModelCatalogV2::builtin();
        let models = catalog.list();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].as_str(), "ovisocr2");
        assert_eq!(models[1].as_str(), "ovisocr3");
        assert_eq!(models[2].as_str(), "paddleocr-vl");
        let ovisocr2_profiles = catalog.profiles(&models[0]).unwrap();
        assert_eq!(
            ovisocr2_profiles
                .iter()
                .map(ProfileId::as_str)
                .collect::<Vec<_>>(),
            ["compact", "balanced", "quality", "reference"]
        );
        // D-7: ovisocr3 declares its actual available subset (spike freeze
        // table) — a single quality rung, not the four-rung mirror.
        let ovisocr3_profiles = catalog.profiles(&models[1]).unwrap();
        assert_eq!(
            ovisocr3_profiles
                .iter()
                .map(ProfileId::as_str)
                .collect::<Vec<_>>(),
            ["quality"]
        );
        // D-7: paddleocr-vl likewise declares one official BF16 rung.
        let paddleocrvl_profiles = catalog.profiles(&models[2]).unwrap();
        assert_eq!(
            paddleocrvl_profiles
                .iter()
                .map(ProfileId::as_str)
                .collect::<Vec<_>>(),
            ["quality"]
        );
    }

    #[test]
    fn paddleocrvl_manifests_resolve_from_the_freeze_table() {
        let catalog = ModelCatalogV2::builtin();
        let model = ModelId::new("paddleocr-vl").unwrap();
        let manifest = catalog
            .manifest(&model, &ProfileId::new("quality").unwrap())
            .unwrap();
        assert_eq!(manifest.adapter_binding.adapter.as_str(), "paddleocr-vl");
        assert_eq!(manifest.quantization, "BF16");
        assert_eq!(manifest.display_name, "PaddleOCR-VL");
        // The unavailable mirror rungs are structurally rejected.
        assert!(matches!(
            catalog.manifest(&model, &ProfileId::new("compact").unwrap()),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        // Auto lands on the only declared rung above the memory floor.
        assert_eq!(
            catalog
                .resolve_profile(&model, "auto", 8)
                .unwrap()
                .as_str(),
            "quality"
        );
    }

    #[test]
    fn ovisocr3_manifests_resolve_from_the_freeze_table() {
        let catalog = ModelCatalogV2::builtin();
        let model = ModelId::new("ovisocr3").unwrap();
        let manifest = catalog
            .manifest(&model, &ProfileId::new("quality").unwrap())
            .unwrap();
        assert_eq!(manifest.adapter_binding.adapter.as_str(), "ovisocr3");
        assert_eq!(manifest.quantization, "Q8_0");
        assert_eq!(manifest.display_name, "OvisOCR3");
        // The unavailable mirror rungs are structurally rejected.
        assert!(matches!(
            catalog.manifest(&model, &ProfileId::new("compact").unwrap()),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        assert!(matches!(
            catalog.profiles(&ModelId::new("qwen3.8").unwrap()),
            Err(InferenceError::UnsupportedModel(_))
        ));
        assert!(matches!(
            catalog.manifest(
                &ModelId::new("qwen3.8").unwrap(),
                &ProfileId::new("quality").unwrap()
            ),
            Err(InferenceError::UnsupportedModel(_))
        ));
    }

    #[test]
    fn auto_resolution_for_a_single_rung_set_is_deterministic() {
        let catalog = ModelCatalogV2::builtin();
        let model = ModelId::new("ovisocr3").unwrap();
        // Below the 6 GiB floor nothing passes (frozen semantics, both models).
        assert!(matches!(
            catalog.resolve_profile(&model, "auto", 4),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        // Every non-failing memory tier lands on the only declared rung
        // (D-7 fallback: declaration-order first available profile).
        assert_eq!(
            catalog.resolve_profile(&model, "auto", 8).unwrap().as_str(),
            "quality"
        );
        assert_eq!(
            catalog
                .resolve_profile(&model, "auto", 64)
                .unwrap()
                .as_str(),
            "quality"
        );
        // The explicit rung passes; foreign profile names are rejected.
        assert_eq!(
            catalog
                .resolve_profile(&model, "quality", 8)
                .unwrap()
                .as_str(),
            "quality"
        );
        assert!(matches!(
            catalog.resolve_profile(&model, "compact", 8),
            Err(InferenceError::UnsupportedProfile(_))
        ));
    }

    #[test]
    fn unknown_models_are_rejected_structurally() {
        let catalog = ModelCatalogV2::builtin();
        let qwen = ModelId::new("qwen3.8").unwrap();
        assert!(matches!(
            catalog.profiles(&qwen),
            Err(InferenceError::UnsupportedModel(_))
        ));
        assert!(matches!(
            catalog.manifest(&qwen, &ProfileId::new("compact").unwrap()),
            Err(InferenceError::UnsupportedModel(_))
        ));
    }

    #[test]
    fn manifest_resolution_rejects_unknown_profiles() {
        let catalog = ModelCatalogV2::builtin();
        let model = ModelId::new("ovisocr2").unwrap();
        assert!(matches!(
            catalog.manifest(&model, &ProfileId::new("draft").unwrap()),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        assert!(
            catalog
                .manifest(&model, &ProfileId::new("quality").unwrap())
                .is_ok()
        );
    }

    #[test]
    fn auto_resolution_follows_the_frozen_memory_rule() {
        let catalog = ModelCatalogV2::builtin();
        let model = ModelId::new("ovisocr2").unwrap();
        // Below the 6 GiB floor nothing passes.
        assert!(matches!(
            catalog.resolve_profile(&model, "auto", 4),
            Err(InferenceError::UnsupportedProfile(_))
        ));
        // Tier ladder: <12 compact, <24 balanced, else quality.
        assert_eq!(
            catalog.resolve_profile(&model, "auto", 8).unwrap().as_str(),
            "compact"
        );
        assert_eq!(
            catalog
                .resolve_profile(&model, "auto", 16)
                .unwrap()
                .as_str(),
            "balanced"
        );
        assert_eq!(
            catalog
                .resolve_profile(&model, "auto", 64)
                .unwrap()
                .as_str(),
            "quality"
        );
        // Concrete profiles pass through unchanged.
        assert_eq!(
            catalog
                .resolve_profile(&model, "reference", 8)
                .unwrap()
                .as_str(),
            "reference"
        );
        // Unknown profile names are structurally rejected.
        assert!(matches!(
            catalog.resolve_profile(&model, "draft", 8),
            Err(InferenceError::UnsupportedProfile(_))
        ));
    }
}
