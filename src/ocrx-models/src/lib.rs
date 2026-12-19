//! Model manifest and cache boundary.

// --- Target-architecture modules (plan §4.1/§8.5) --------------------------
// The legacy flat API below stays until T086 deletes it; new production code
// must use these modules and the [`ModelManagerImpl`] only.

pub mod builtin;
pub mod cache;
pub mod catalog;
pub mod custom;
pub mod install;
pub mod layout;
pub mod plan;
pub mod recommend;
pub mod remove;
pub mod transport;
pub mod verify;

pub use catalog::ModelCatalogV2;
pub use transport::{CurlTransport, FakeTransport, LocalCopyTransport};

/// Resolves the model cache root through the SINGLE resolution entry
/// (requirement D-14, custom-ocr-model §10.1): `OCRX_MODEL_CACHE` overrides
/// only the root; without it the platform-standard default applies (frozen
/// WP.1 rule: Windows `%LOCALAPPDATA%` (falling back to
/// `%USERPROFILE%\AppData\Local`), macOS `$HOME/Library/Caches`, and a
/// temp-dir root for service accounts without a home — never the current
/// directory). Every face — register/check/model/doctor/scan — MUST
/// resolve through this function so a cache-root override is visible to
/// the whole product (the historical scan-path fork is the bug this fixes,
/// requirement appendix A-A6).
#[must_use]
pub fn default_cache_root() -> std::path::PathBuf {
    if let Some(override_root) =
        std::env::var_os("OCRX_MODEL_CACHE").filter(|value| !value.is_empty())
    {
        return std::path::PathBuf::from(override_root);
    }
    if cfg!(target_os = "windows") {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return std::path::PathBuf::from(local);
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return std::path::PathBuf::from(profile)
                .join("AppData")
                .join("Local");
        }
    }
    if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::PathBuf::from(home)
                .join("Library")
                .join("Caches");
        }
    }
    std::env::temp_dir().join("ocrx").join("models")
}

/// Production model manager (plan §8.5): implements the inference API's
/// [`ModelManager`] over the static catalog, cache layout, install
/// transactions, verification, and removal. Binding verification goes
/// through the injected [`ocrx_inference_api::BindingVerifier`] port
/// (RBLK-9) — this crate never reads the inference registry itself and must
/// never depend on `ocrx-inference`.
pub struct ModelManagerImpl {
    catalog: catalog::ModelCatalogV2,
    cache_root: std::path::PathBuf,
    binding_verifier: Box<dyn ocrx_inference_api::BindingVerifier>,
    transport: Box<dyn transport::Transport>,
    /// Free bytes on the cache volume (probe injectable; `None` skips the
    /// install preflight).
    available_bytes: Option<u64>,
    /// N2 (npm-primary-distribution v0.3 §5.6): process-wide install
    /// progress printer. The scan-triggered auto-install goes through the
    /// [`ocrx_inference_api::ModelManager::install`] trait face, which has
    /// no observer parameter — the host attaches a printer here instead and
    /// every transaction (this face and `install_reported` without an
    /// explicit observer) streams its events to it.
    install_progress_printer: Option<Box<InstallProgressPrinter>>,
}

/// Boxed install-progress callback shared by the N2 printer field and its
/// setter (clippy::type_complexity factoring).
pub type InstallProgressPrinter = dyn for<'event> Fn(&install::InstallEvent<'event>) + Send + Sync;

impl ModelManagerImpl {
    #[must_use]
    pub fn new(
        cache_root: std::path::PathBuf,
        binding_verifier: Box<dyn ocrx_inference_api::BindingVerifier>,
        transport: Box<dyn transport::Transport>,
        available_bytes: Option<u64>,
    ) -> Self {
        Self {
            catalog: catalog::ModelCatalogV2::builtin(),
            cache_root,
            binding_verifier,
            transport,
            available_bytes,
            install_progress_printer: None,
        }
    }

    /// N2: attaches the install progress printer (see the field docs).
    /// Pass `None` to detach.
    pub fn set_install_progress_printer(&mut self, printer: Option<Box<InstallProgressPrinter>>) {
        self.install_progress_printer = printer;
    }

    #[must_use]
    pub fn catalog(&self) -> &catalog::ModelCatalogV2 {
        &self.catalog
    }

    #[must_use]
    pub fn cache_root(&self) -> &std::path::Path {
        &self.cache_root
    }

    /// The on-disk custom registry for THIS cache root (register/check/
    /// unregister faces, §7.1).
    #[must_use]
    pub fn registry(&self) -> custom::registry::CustomRegistry {
        custom::registry::CustomRegistry::new(&self.cache_root)
    }

    /// Whether `model` resolves from the user registry (custom) rather than
    /// the builtin catalog.
    #[must_use]
    pub fn is_custom(&self, model: &ocrx_inference_api::ModelId) -> bool {
        !catalog::is_builtin(model) && self.registry().get(model.as_str()).is_some()
    }

    /// The adapter id a model's execution semantics derive from (D-6/D-16):
    /// custom models read their manifest's declared adapter; builtins map
    /// 1:1 (documented coincidence — the builtin ovisocr2's adapter IS
    /// ovisocr2, requirement D-6; a drift guard test pins it).
    ///
    /// # Errors
    ///
    /// [`UnsupportedModel`] for ids in neither layer.
    pub fn adapter_of(
        &self,
        model: &ocrx_inference_api::ModelId,
    ) -> Result<String, ocrx_inference_api::InferenceError> {
        if catalog::is_builtin(model) {
            return Ok(model.as_str().to_owned());
        }
        self.registry()
            .get(model.as_str())
            .map(|entry| entry.effective_manifest.adapter)
            .ok_or_else(|| ocrx_inference_api::InferenceError::UnsupportedModel(model.to_string()))
    }

    /// Layered profile resolution: builtin catalog ⊕ user registry (§10.1).
    ///
    /// # Errors
    ///
    /// [`UnsupportedModel`] for ids in neither layer;
    /// [`UnsupportedProfile`] for undeclared profiles and the memory floor.
    pub fn profiles(
        &self,
        model: &ocrx_inference_api::ModelId,
    ) -> Result<Vec<ocrx_inference_api::ProfileId>, ocrx_inference_api::InferenceError> {
        catalog::layered_profiles(&self.cache_root, model)
    }

    /// Layered manifest resolution: builtin catalog ⊕ user registry.
    ///
    /// # Errors
    ///
    /// Unsupported model/profile categories from the layered catalog.
    pub fn manifest(
        &self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
    ) -> Result<ocrx_inference_api::ModelManifest, ocrx_inference_api::InferenceError> {
        catalog::layered_manifest(&self.cache_root, model, profile)
    }

    /// Layered profile selection (`auto` → builtin memory ladder or custom
    /// fixed-vocabulary first-declared, D-20; explicit profiles validated
    /// against the model's own layer).
    ///
    /// # Errors
    ///
    /// Unsupported model/profile categories; the frozen 6 GiB floor.
    pub fn resolve_profile(
        &self,
        model: &ocrx_inference_api::ModelId,
        requested: &str,
        memory_gb: u64,
    ) -> Result<ocrx_inference_api::ProfileId, ocrx_inference_api::InferenceError> {
        catalog::layered_resolve_profile(&self.cache_root, model, requested, memory_gb)
    }

    /// Content-only verification (no binding port): used by prepare's
    /// asset-readiness step before deciding to install.
    ///
    /// # Errors
    ///
    /// Missing/hash categories from the content verifier.
    pub fn verify_content_only(
        &self,
        manifest: &ocrx_inference_api::ModelManifest,
    ) -> Result<(), ocrx_inference_api::InferenceError> {
        verify::verify_content(&self.cache_root, manifest)
    }

    /// Resolves every manifest asset to its cache path (role-ordered).
    ///
    /// # Errors
    ///
    /// Cache-layout errors.
    pub fn required_asset_paths(
        &self,
        manifest: &ocrx_inference_api::ModelManifest,
    ) -> Result<
        Vec<(ocrx_inference_api::AssetRole, std::path::PathBuf)>,
        ocrx_inference_api::InferenceError,
    > {
        cache::manifest_asset_paths(&self.cache_root, manifest)
    }

    /// C2 face (plan D-5/D-7): install with the full run report. The observer
    /// receives the stage/progress events (CLI stderr lines); the report
    /// carries the machine-readable statistics. Signal handling is enabled
    /// (best-effort `.part` purge on termination).
    ///
    /// # Errors
    ///
    /// Offline/license/disk/transport/hash/lock categories.
    #[allow(clippy::too_many_arguments)] // trait install + observer (C2 face)
    pub fn install_reported(
        &mut self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
        offline: bool,
        non_interactive: bool,
        license_accepted: bool,
        interaction: &mut dyn ocrx_inference_api::InstallInteraction,
        observer: Option<install::InstallObserver<'_>>,
    ) -> Result<install::InstallRunReport, ocrx_inference_api::InferenceError> {
        let manifest = self.manifest(model, profile)?;
        // N2: no explicit observer falls back to the host-attached printer.
        let observer = observer.or_else(|| {
            self.install_progress_printer
                .as_ref()
                .map(|boxed| &**boxed as install::InstallObserver<'_>)
        });
        let policy = ocrx_inference_api::InstallPolicy {
            offline,
            non_interactive,
            license_accepted,
        };
        install::install_with_report(install::InstallContext {
            manifest: &manifest,
            cache_root: &self.cache_root,
            policy,
            transport: self.transport.as_ref(),
            interaction,
            available_bytes: self.available_bytes,
            observer,
            progress_interval: None,
            // N7 (npm-primary-distribution v0.3 §5.6): the CLI runs ONE
            // global signal handler; the transaction only publishes its
            // `.part` paths to the signal_purge slot. `true` would install
            // a wholesale handler here and shadow the host's contract.
            handle_signals: false,
            origin: None,
        })
    }

    /// C2 face for a RESOLVED manifest (requirement custom-ocr-model
    /// Â§7.4): the CLI expands + source-resolves custom manifests itself
    /// (explicit --assets vs the recorded local dir, D-13) and drives the
    /// SAME transaction with the custom receipt additive fields (D-9).
    #[allow(clippy::too_many_arguments)]
    pub fn install_reported_for_manifest(
        &mut self,
        manifest: &ocrx_inference_api::ModelManifest,
        offline: bool,
        non_interactive: bool,
        license_accepted: bool,
        interaction: &mut dyn ocrx_inference_api::InstallInteraction,
        observer: Option<install::InstallObserver<'_>>,
    ) -> Result<install::InstallRunReport, ocrx_inference_api::InferenceError> {
        let policy = ocrx_inference_api::InstallPolicy {
            offline,
            non_interactive,
            license_accepted,
        };
        // N2: no explicit observer falls back to the host-attached printer.
        let observer = observer.or_else(|| {
            self.install_progress_printer
                .as_ref()
                .map(|boxed| &**boxed as install::InstallObserver<'_>)
        });
        install::install_with_report(install::InstallContext {
            manifest,
            cache_root: &self.cache_root,
            policy,
            transport: self.transport.as_ref(),
            interaction,
            available_bytes: self.available_bytes,
            observer,
            progress_interval: None,
            // N7: delegated, see install_reported above.
            handle_signals: false,
            origin: Some("custom"),
        })
    }
}

impl ocrx_inference_api::ModelManager for ModelManagerImpl {
    fn list(
        &self,
    ) -> Result<Vec<ocrx_inference_api::ModelSummary>, ocrx_inference_api::InferenceError> {
        let mut summaries = Vec::new();
        for model in self.catalog.list() {
            let mut profiles = Vec::new();
            for profile in self.catalog.profiles(&model)? {
                let manifest = self.manifest(&model, &profile)?;
                let installed = verify::is_installed(&self.cache_root, &manifest)?;
                profiles.push(ocrx_inference_api::ProfileSummary {
                    profile,
                    quantization: manifest.quantization,
                    installed,
                });
            }
            // D-7: display metadata comes from the declaration-order FIRST
            // available profile (ovisocr2: compact → byte-identical to the
            // historical display source; ovisocr3: quality). A profile set
            // without `compact` no longer makes list/info fail.
            let first_profile = self
                .catalog
                .profiles(&model)?
                .first()
                .cloned()
                .expect("declared models always have at least one profile");
            let first = self.manifest(&model, &first_profile)?;
            summaries.push(ocrx_inference_api::ModelSummary {
                model,
                display: ocrx_inference_api::ModelDisplayMeta {
                    display_name: first.display_name,
                    family: first.family,
                    quantization: first.quantization,
                },
                revision: first.source_revision,
                profiles,
            });
        }
        // D-11: custom rows are APPENDED after the builtin declaration
        // order; the builtin face stays byte-identical when the registry
        // is empty.
        for entry in self.registry().list() {
            let model = match ocrx_inference_api::ModelId::new(&entry.model) {
                Ok(model) => model,
                // Corrupt entries degrade upstream; list_with_warnings
                // already filtered malformed files, so this is defensive.
                Err(_) => continue,
            };
            let mut profiles = Vec::new();
            let mut first_manifest = None;
            for profile in self.profiles(&model).unwrap_or_default() {
                let Ok(manifest) = self.manifest(&model, &profile) else {
                    continue;
                };
                let installed = verify::is_installed(&self.cache_root, &manifest)?;
                let quantization = manifest.quantization.clone();
                first_manifest.get_or_insert(manifest);
                profiles.push(ocrx_inference_api::ProfileSummary {
                    profile,
                    quantization,
                    installed,
                });
            }
            let Some(first) = first_manifest else {
                continue;
            };
            summaries.push(ocrx_inference_api::ModelSummary {
                model,
                display: ocrx_inference_api::ModelDisplayMeta {
                    display_name: first.display_name,
                    family: first.family,
                    quantization: first.quantization,
                },
                revision: first.source_revision,
                profiles,
            });
        }
        Ok(summaries)
    }

    fn info(
        &self,
        model: &ocrx_inference_api::ModelId,
    ) -> Result<ocrx_inference_api::ModelDetail, ocrx_inference_api::InferenceError> {
        let mut profiles = Vec::new();
        let mut bindings = None;
        for profile in self.profiles(model)? {
            let manifest = self.manifest(model, &profile)?;
            let installed = verify::is_installed(&self.cache_root, &manifest)?;
            bindings.get_or_insert((
                manifest.runtime_binding.clone(),
                manifest.adapter_binding.clone(),
                manifest.license_id.clone(),
            ));
            profiles.push(ocrx_inference_api::ProfileSummary {
                profile,
                quantization: manifest.quantization,
                installed,
            });
        }
        let (runtime_binding, adapter_binding, license_id) = bindings.ok_or_else(|| {
            ocrx_inference_api::InferenceError::UnsupportedModel(model.to_string())
        })?;
        // D-7: display metadata from the declaration-order first available
        // profile (not a fixed `compact` — missing-compact sets stay valid).
        // Layered (D-11): custom models resolve through the registry.
        let first_profile = self
            .profiles(model)?
            .first()
            .cloned()
            .expect("declared models always have at least one profile");
        let first = self.manifest(model, &first_profile)?;
        Ok(ocrx_inference_api::ModelDetail {
            summary: ocrx_inference_api::ModelSummary {
                model: model.clone(),
                display: ocrx_inference_api::ModelDisplayMeta {
                    display_name: first.display_name,
                    family: first.family,
                    quantization: first.quantization,
                },
                revision: first.source_revision,
                profiles,
            },
            runtime: ocrx_inference_api::RuntimeIdentity {
                runtime: runtime_binding.runtime,
                wrapper_version: runtime_binding.wrapper_version,
                sys_version: runtime_binding.sys_version,
                upstream_revision: runtime_binding.upstream_revision,
            },
            adapter: ocrx_inference_api::AdapterIdentity {
                adapter: adapter_binding.adapter,
                version: adapter_binding.version,
            },
            license_id,
        })
    }

    fn recommend(
        &self,
        model: &ocrx_inference_api::ModelId,
        resources: &ocrx_inference_api::ResourceSnapshot,
    ) -> Result<ocrx_inference_api::ProfileRecommendation, ocrx_inference_api::InferenceError> {
        // Custom models NEVER ride the memory ladder (D-20): auto = first
        // declared entry of the fixed vocabulary, floor error unchanged.
        let profile = if self.is_custom(model) {
            self.resolve_profile(model, "auto", resources.memory_gb)?
        } else {
            let profile_ids = self.catalog.profiles(model)?;
            let names: Vec<&str> = profile_ids
                .iter()
                .map(ocrx_inference_api::ProfileId::as_str)
                .collect();
            recommend::recommend_profile(&names, resources.memory_gb)?
        };
        Ok(ocrx_inference_api::ProfileRecommendation {
            // The recommend face is per-model by contract (an explicit
            // --model never crosses models here); the implicit-default
            // cross-model fallback lives in
            // recommend::recommend_default_selection and is wired at the
            // CLI entry where the implicit/explicit distinction is known.
            model: model.clone(),
            rationale: format!("frozen memory ladder for {} GiB", resources.memory_gb),
            profile,
        })
    }

    fn install_plan(
        &self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
    ) -> Result<ocrx_inference_api::InstallPlan, ocrx_inference_api::InferenceError> {
        let manifest = self.manifest(model, profile)?;
        let mut items = Vec::new();
        for asset in &manifest.assets {
            let path = cache::asset_cache_path(&self.cache_root, &manifest, &asset.role)?;
            let cached = path.is_file()
                && std::fs::metadata(&path)
                    .map(|m| m.len() == asset.byte_len)
                    .unwrap_or(false);
            items.push(ocrx_inference_api::InstallPlanItem {
                role: asset.role.clone(),
                url: asset.source.as_https_url().unwrap_or_default().to_owned(),
                byte_len: asset.byte_len,
                cached,
            });
        }
        Ok(ocrx_inference_api::InstallPlan {
            model: model.clone(),
            profile: profile.clone(),
            license_id: manifest.license_id,
            items,
        })
    }

    fn install(
        &mut self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
        offline: bool,
        non_interactive: bool,
        license_accepted: bool,
        interaction: &mut dyn ocrx_inference_api::InstallInteraction,
    ) -> Result<ocrx_inference_api::InstallReceipt, ocrx_inference_api::InferenceError> {
        // N2: the trait face has no observer parameter; install_reported
        // falls back to the host-attached progress printer (see below).
        self.install_reported(
            model,
            profile,
            offline,
            non_interactive,
            license_accepted,
            interaction,
            None,
        )
        .map(|report| report.receipt)
    }

    fn verify(
        &self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
    ) -> Result<(), ocrx_inference_api::InferenceError> {
        let manifest = self.manifest(model, profile)?;
        verify::verify_profile(&self.cache_root, &manifest, self.binding_verifier.as_ref())
    }

    fn remove(
        &mut self,
        model: &ocrx_inference_api::ModelId,
        profile: &ocrx_inference_api::ProfileId,
    ) -> Result<ocrx_inference_api::RemoveReport, ocrx_inference_api::InferenceError> {
        remove::remove_profile(&self.cache_root, model, profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::{InferenceError, ModelManager};

    struct AcceptAllVerifier;

    impl ocrx_inference_api::BindingVerifier for AcceptAllVerifier {
        fn verify_binding(
            &self,
            _manifest: &ocrx_inference_api::ModelManifest,
        ) -> Result<(), InferenceError> {
            Ok(())
        }
    }

    #[test]
    fn list_and_info_derive_display_from_the_first_available_profile() {
        // D-7/C15: the display source is the declaration-order first
        // available profile — ovisocr2 keeps the historical compact display
        // (byte-identical), ovisocr3 (single quality rung) displays Q8_0
        // instead of failing on a missing compact manifest.
        let root =
            std::env::temp_dir().join(format!("ocrx-manager-display-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp cache root");
        let manager = ModelManagerImpl::new(
            root.clone(),
            Box::new(AcceptAllVerifier),
            Box::new(crate::transport::FakeTransport::new()),
            None,
        );
        let summaries = manager.list().expect("list works for all models");
        assert_eq!(summaries.len(), 3);
        assert_eq!(summaries[0].model.as_str(), "ovisocr2");
        assert_eq!(summaries[0].display.quantization, "Q4_K_M");
        assert_eq!(summaries[1].model.as_str(), "ovisocr3");
        assert_eq!(summaries[1].display.quantization, "Q8_0");
        assert_eq!(summaries[1].display.display_name, "OvisOCR3");
        assert_eq!(summaries[2].model.as_str(), "paddleocr-vl");
        assert_eq!(summaries[2].display.quantization, "BF16");
        assert_eq!(summaries[2].display.display_name, "PaddleOCR-VL");
        assert_eq!(
            summaries[1]
                .profiles
                .iter()
                .map(|profile| profile.profile.as_str())
                .collect::<Vec<_>>(),
            ["quality"]
        );

        let model = ocrx_inference_api::ModelId::new("ovisocr3").unwrap();
        let detail = manager.info(&model).expect("info works for ovisocr3");
        assert_eq!(detail.summary.display.quantization, "Q8_0");
        assert_eq!(detail.adapter.adapter.as_str(), "ovisocr3");
        assert_eq!(detail.runtime.wrapper_version, "0.1.161");
        assert_eq!(detail.license_id, "apache-2.0");
        // Unknown models still fail loudly.
        assert!(
            manager
                .info(&ocrx_inference_api::ModelId::new("qwen3.8").unwrap())
                .is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn install_plans_cover_both_models_from_their_freeze_tables() {
        // O3-T14 management face (via the manager, not the CLI): each
        // model's install plan carries its own URL base, byte sizes, and
        // cache paths; nothing is hardcoded to one model.
        let root = std::env::temp_dir().join(format!("ocrx-manager-plan-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp cache root");
        let manager = ModelManagerImpl::new(
            root.clone(),
            Box::new(AcceptAllVerifier),
            Box::new(crate::transport::FakeTransport::new()),
            None,
        );
        let plan2 = manager
            .install_plan(
                &ocrx_inference_api::ModelId::new("ovisocr2").unwrap(),
                &ocrx_inference_api::ProfileId::new("compact").unwrap(),
            )
            .unwrap();
        assert_eq!(plan2.items.len(), 2);
        assert!(
            plan2.items.iter().all(|item| item
                .url
                .starts_with("https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/")),
            "ovisocr2 urls: {:?}",
            plan2.items
        );
        let plan3 = manager
            .install_plan(
                &ocrx_inference_api::ModelId::new("ovisocr3").unwrap(),
                &ocrx_inference_api::ProfileId::new("quality").unwrap(),
            )
            .unwrap();
        assert_eq!(plan3.items.len(), 2);
        assert_eq!(plan3.license_id, "apache-2.0");
        let model_item = plan3
            .items
            .iter()
            .find(|item| item.role.as_str() == "model")
            .unwrap();
        assert_eq!(model_item.byte_len, 811_843_712);
        assert!(
            model_item
                .url
                .starts_with("https://huggingface.co/michalland/OvisOCR3-GGUF/resolve/"),
            "ovisocr3 url: {}",
            model_item.url
        );
        assert!(!model_item.cached, "empty cache: nothing pre-cached");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recommendation_goes_through_the_generalized_fallback_per_model() {
        // C15: `recommend` (manager face) and catalog auto resolve share the
        // same generalized rule — the single-rung ovisocr3 set resolves
        // deterministically at every non-floor memory tier.
        let root =
            std::env::temp_dir().join(format!("ocrx-manager-recommend-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp cache root");
        let manager = ModelManagerImpl::new(
            root.clone(),
            Box::new(AcceptAllVerifier),
            Box::new(crate::transport::FakeTransport::new()),
            None,
        );
        let model = ocrx_inference_api::ModelId::new("ovisocr3").unwrap();
        for memory_gb in [6, 8, 16, 24, 128] {
            let recommendation = manager
                .recommend(
                    &model,
                    &ocrx_inference_api::ResourceSnapshot {
                        memory_gb,
                        metal_available: false,
                        cuda_available: false,
                        vulkan_available: false,
                        cpu_available: true,
                    },
                )
                .expect("recommend works for a non-empty profile set");
            assert_eq!(recommendation.profile.as_str(), "quality");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Registers one synthetic custom model into a temp cache root.
    fn register_custom(
        root: &std::path::Path,
        model: &str,
        adapter: &str,
        profiles: &[(&str, &str)],
    ) -> custom::registry::RegistryEntry {
        let entry = custom::registry::test_support::entry(model, adapter, profiles, None);
        custom::registry::CustomRegistry::new(root)
            .write(&entry)
            .expect("registry write");
        entry
    }

    fn manager_at(root: &std::path::Path) -> ModelManagerImpl {
        ModelManagerImpl::new(
            root.to_path_buf(),
            Box::new(AcceptAllVerifier),
            Box::new(crate::transport::FakeTransport::new()),
            None,
        )
    }

    #[test]
    fn custom_models_join_the_catalog_after_the_builtins() {
        // §7.4/D-11: the layered directory is builtin ⊕ custom — custom
        // rows are APPENDED after the builtin declaration order.
        let root = std::env::temp_dir().join(format!("ocrx-manager-layer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let entry = register_custom(
            &root,
            "layered-ft",
            "ovisocr2",
            &[("compact", "Q4_K_M"), ("balanced", "Q5_K_M")],
        );
        let manager = manager_at(&root);
        let summaries = manager.list().unwrap();
        assert_eq!(summaries.len(), 4, "builtin three + one custom");
        assert_eq!(summaries[3].model.as_str(), "layered-ft");
        assert_eq!(summaries[3].revision, entry.revision);
        assert_eq!(
            summaries[3]
                .profiles
                .iter()
                .map(|profile| profile.profile.as_str())
                .collect::<Vec<_>>(),
            ["compact", "balanced"],
            "custom profiles ride the fixed vocabulary order (D-20)"
        );
        // info resolves the custom model with its own adapter binding.
        let model = ocrx_inference_api::ModelId::new("layered-ft").unwrap();
        let detail = manager.info(&model).unwrap();
        assert_eq!(detail.adapter.adapter.as_str(), "ovisocr2");
        assert_eq!(detail.runtime.wrapper_version, "0.1.161");
        assert_eq!(detail.license_id, "apache-2.0");
        // install_plan + verify resolve the expanded manifests.
        let plan = manager
            .install_plan(
                &model,
                &ocrx_inference_api::ProfileId::new("compact").unwrap(),
            )
            .unwrap();
        assert_eq!(plan.items.len(), 2);
        assert!(plan.items.iter().all(|item| !item.url.is_empty()));
        assert!(
            manager
                .verify(
                    &model,
                    &ocrx_inference_api::ProfileId::new("balanced").unwrap()
                )
                .is_err(),
            "assets not installed: content check fails"
        );
        // Unknown profiles of KNOWN custom models are profile errors.
        assert!(matches!(
            manager.verify(
                &model,
                &ocrx_inference_api::ProfileId::new("quality").unwrap()
            ),
            Err(ocrx_inference_api::InferenceError::UnsupportedProfile(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_auto_resolution_is_the_fixed_vocabulary_order_with_the_memory_floor() {
        // §7.4/D-20: custom `auto` = first DECLARED entry of the fixed
        // vocabulary (never the memory ladder, never the JSON order); the
        // <6 GiB floor error is unchanged.
        let root = std::env::temp_dir().join(format!("ocrx-manager-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        register_custom(
            &root,
            "auto-ft",
            "ovisocr3",
            &[("quality", "Q8_0"), ("compact", "Q4_K_M")],
        );
        let manager = manager_at(&root);
        let model = ocrx_inference_api::ModelId::new("auto-ft").unwrap();
        // Vocabulary order first declared: compact (quality is second).
        assert_eq!(
            manager
                .resolve_profile(&model, "auto", 64)
                .unwrap()
                .as_str(),
            "compact"
        );
        // The 6 GiB floor error is frozen for custom models too.
        assert!(matches!(
            manager.resolve_profile(&model, "auto", 4),
            Err(ocrx_inference_api::InferenceError::UnsupportedProfile(detail))
                if detail.contains("6 GiB")
        ));
        // Explicit declared profile passes; foreign ones fail.
        assert_eq!(
            manager
                .resolve_profile(&model, "quality", 8)
                .unwrap()
                .as_str(),
            "quality"
        );
        assert!(matches!(
            manager.resolve_profile(&model, "reference", 8),
            Err(ocrx_inference_api::InferenceError::UnsupportedProfile(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_adapter_of_is_the_documented_one_to_one_coincidence() {
        // D-6: "内置 ovisocr2 的 adapter 恰为 ovisocr2" — the 1:1 mapping
        // adapter_of relies on must never drift from the builtin manifests'
        // real adapter bindings.
        let root =
            std::env::temp_dir().join(format!("ocrx-manager-adapter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let manager = manager_at(&root);
        for model in ["ovisocr2", "ovisocr3", "paddleocr-vl"] {
            let id = ocrx_inference_api::ModelId::new(model).unwrap();
            assert_eq!(manager.adapter_of(&id).unwrap(), model);
            let manifest = manager
                .manifest(&id, &manager.profiles(&id).unwrap()[0])
                .unwrap();
            assert_eq!(manifest.adapter_binding.adapter.as_str(), model);
        }
        assert!(
            manager
                .adapter_of(&ocrx_inference_api::ModelId::new("ghost").unwrap())
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_registry_keeps_every_builtin_face_unchanged() {
        // G2/V1: with zero registered custom models the manager behaves
        // exactly like the builtin-only catalog.
        let root = std::env::temp_dir().join(format!("ocrx-manager-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let manager = manager_at(&root);
        assert_eq!(manager.list().unwrap().len(), 3);
        assert!(
            manager
                .resolve_profile(
                    &ocrx_inference_api::ModelId::new("ovisocr2").unwrap(),
                    "auto",
                    16
                )
                .is_ok()
        );
        assert!(
            manager
                .info(&ocrx_inference_api::ModelId::new("ghost").unwrap())
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_progress_printer_receives_events_from_both_install_faces() {
        // N2 (npm-primary-distribution v0.3 §5.6): the scan-triggered
        // auto-install goes through the trait `install` face, which has no
        // observer parameter — the host-attached printer must carry the
        // progress events for it, and `install_reported` without an
        // explicit observer falls back to the same printer. The transport
        // always fails, which keeps the test offline; `lock-acquired` and
        // `download-start` are emitted before the first transfer attempt,
        // so a failed install still proves the stream is wired.
        use std::sync::{Arc, Mutex};

        struct AcceptingInteraction;
        impl ocrx_inference_api::InstallInteraction for AcceptingInteraction {
            fn confirm_download(
                &mut self,
                _proposals: &[ocrx_inference_api::DownloadProposal],
            ) -> Result<bool, InferenceError> {
                Ok(true)
            }
        }

        let root = std::env::temp_dir().join(format!("ocrx-manager-n2-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp cache root");
        let mut manager = ModelManagerImpl::new(
            root.clone(),
            Box::new(AcceptAllVerifier),
            Box::new(crate::transport::FakeTransport::new()),
            None,
        );
        let stages: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stages);
        manager.set_install_progress_printer(Some(Box::new(move |event| {
            sink.lock().unwrap().push(event.stage_name());
        })));

        // Face 1: the trait face (the scan auto-install path).
        let mut interaction = AcceptingInteraction;
        let trait_result = manager.install(
            &ocrx_inference_api::ModelId::new("ovisocr2").unwrap(),
            &ocrx_inference_api::ProfileId::new("compact").unwrap(),
            false,
            true,
            true,
            &mut interaction,
        );
        assert!(trait_result.is_err(), "the fake transport always fails");
        {
            let seen = stages.lock().unwrap();
            assert!(
                seen.contains(&"lock-acquired") && seen.contains(&"download-start"),
                "trait face must stream events to the printer: {seen:?}"
            );
        }

        // Face 2: install_reported without an explicit observer.
        stages.lock().unwrap().clear();
        let mut interaction = AcceptingInteraction;
        let reported_result = manager.install_reported(
            &ocrx_inference_api::ModelId::new("ovisocr2").unwrap(),
            &ocrx_inference_api::ProfileId::new("compact").unwrap(),
            false,
            true,
            true,
            &mut interaction,
            None,
        );
        assert!(reported_result.is_err(), "the fake transport always fails");
        let seen = stages.lock().unwrap();
        assert!(
            seen.contains(&"lock-acquired") && seen.contains(&"download-start"),
            "install_reported(None) must fall back to the printer: {seen:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
