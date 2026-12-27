//! `InferenceServiceImpl` (plan §5.5/§8.8): the fixed prepare order —
//! resolve catalog → select profile → verify binding → select device →
//! check assets → install if needed → create runtime (GPU→CPU fallback) →
//! create adapter/session — and the session that runs encode → generate →
//! decode per submit.

use ocrx_inference_api::{
    AdapterId, BackendHandle, BackendId, DECODE_GENERATION, InferenceError, InferenceService,
    InferenceSession, ModelDisplayMeta, ModelId, ModelIdentity, ModelManifest, PrepareRequest,
    PreparedInference, ProtocolAdapter, RuntimeTelemetry, StaticInferenceIdentity, StepProfile,
    TaskRequest, TaskResponse,
};
use ocrx_inference_api::{DeviceManager, ModelManager};
use ocrx_models::ModelManagerImpl;
use ocrx_primitives::{CancellationToken, GenerationProgress};

use crate::binding;
use crate::device::DeviceManagerImpl;
use crate::registry;

/// Production service: catalog+assets via [`ModelManagerImpl`], devices via
/// [`DeviceManagerImpl`], backend loading via the injected factory.
pub struct InferenceServiceImpl {
    manager: ModelManagerImpl,
    devices: DeviceManagerImpl,
    factory: Box<dyn ocrx_inference_api::RuntimeFactory>,
}

impl InferenceServiceImpl {
    #[must_use]
    pub fn new(
        manager: ModelManagerImpl,
        devices: DeviceManagerImpl,
        factory: Box<dyn ocrx_inference_api::RuntimeFactory>,
    ) -> Self {
        Self {
            manager,
            devices,
            factory,
        }
    }

    /// The model manager (shared with the CLI's model/doctor commands).
    #[must_use]
    pub fn manager(&self) -> &ModelManagerImpl {
        &self.manager
    }

    #[must_use]
    pub fn manager_mut(&mut self) -> &mut ModelManagerImpl {
        &mut self.manager
    }

    #[must_use]
    pub fn devices(&self) -> &DeviceManagerImpl {
        &self.devices
    }

    /// Builds the model-side identity from a resolved manifest (assets
    /// sorted by role, per-asset pinned metadata).
    fn model_identity(
        model: &ModelId,
        manifest: &ocrx_inference_api::ModelManifest,
    ) -> Result<ModelIdentity, InferenceError> {
        let assets = manifest
            .assets
            .iter()
            .map(|asset| ocrx_inference_api::AssetIdentity {
                role: asset.role.clone(),
                sha256: asset.sha256.clone(),
                byte_len: asset.byte_len,
            })
            .collect();
        ModelIdentity::new(
            model.clone(),
            manifest.profile.clone(),
            manifest.source_revision.clone(),
            assets,
        )
        .map_err(|error| InferenceError::InvalidManifest(error.to_string()))
    }

    fn display_meta(manifest: &ocrx_inference_api::ModelManifest) -> ModelDisplayMeta {
        ModelDisplayMeta {
            display_name: manifest.display_name.clone(),
            family: manifest.family.clone(),
            quantization: manifest.quantization.clone(),
        }
    }
}

/// N9 (npm-primary-distribution v0.3 §5.6): the GPU→CPU load-failure
/// fallback applies ONLY to the auto path. An explicitly requested device
/// keeps its loud failure — the CLI surfaces it as a diagnosable error (the
/// same face as an unavailable explicit device) instead of silently running
/// on a backend the user did not ask for.
#[must_use]
fn fallback_to_cpu_allowed(requested_device: &str, actual_backend: &BackendId) -> bool {
    requested_device == "auto" && actual_backend.as_str() != "cpu"
}

impl InferenceService for InferenceServiceImpl {
    /// Prepares one session (plan §5.5 fixed order; a GPU initialization
    /// failure at load time falls back to CPU with a warning and re-selects
    /// the floor batch depth; an explicitly unavailable device at select
    /// time fails loudly).
    ///
    /// # Errors
    ///
    /// Structured categories for whichever fixed step failed.
    fn prepare(
        &mut self,
        request: PrepareRequest,
        interaction: &mut dyn ocrx_inference_api::InstallInteraction,
    ) -> Result<PreparedInference, InferenceError> {
        // 1. Resolve the catalog (auto → concrete profile via the frozen
        // memory rule, shared with static_identity).
        let snapshot = self.devices.snapshot();
        let profile = self.manager.resolve_profile(
            &request.model,
            &request.requested_profile,
            snapshot.memory_gb,
        )?;
        // 2. Manifest + binding verification (registry-backed, same port
        // semantics as `model verify`).
        let manifest = self.manager.manifest(&request.model, &profile)?;
        binding::check_binding(
            &manifest,
            &registry::runtime_identity(),
            &registry::adapter_identity_for_adapter(&manifest.adapter_binding.adapter)?,
        )?;
        // 3. Device selection: explicit-unavailable fails here, before any
        // asset work.
        let requested_backend = self.devices.select(&request.requested_device)?;
        // N8 (npm-primary-distribution v0.3 §5.6, 2026-12-17 revision): the
        // auto path REQUIRES a discrete GPU (the select gate). A mixed
        // discrete+iGPU host keeps llama.cpp's DEFAULT behavior — layers
        // split across every Vulkan device — deliberately: the model is
        // small enough that splitting buys no capacity, and "splitting
        // slows it down / iGPU allocation fails" are both untested guesses,
        // so no `GGML_VK_VISIBLE_DEVICES` pin. Revisit only with real
        // dual-GPU hardware evidence (the discrete probe in probe.rs already
        // yields loader-order indices if a pin ever needs wiring).
        // 4. Asset readiness: content check → install if missing per the
        // policy. Already-verified assets never download (idempotent).
        let installed = self.manager.verify_content_only(&manifest).is_ok();
        if !installed {
            self.manager.install(
                &request.model,
                &profile,
                request.install.offline,
                request.install.non_interactive,
                request.install.license_accepted,
                interaction,
            )?;
        }
        // Review BLK-2 observability (upstream contract): one stderr line
        // per full asset resolution+verification, gated by the established
        // debug channel so the gated orchestration test can assert
        // verify-once-per-invocation. prepare runs once per invocation —
        // documents after the first reuse the prepared session untouched.
        if ocrx_inference_api::StepProfile::env_enabled() {
            eprintln!("[model] resolved and verified profile={profile}");
        }
        // 5. Load the runtime; GPU initialization failure falls back to CPU
        // with a warning and the re-selected floor depth.
        let mut warnings = Vec::new();
        let mut actual_backend = requested_backend.clone();
        let mut batch_depth = self
            .devices
            .window_depth(self.devices.vram_bytes(&requested_backend))
            .min(batch_depth_floor_for(&manifest.adapter_binding.adapter));
        let asset_paths = self.manager.required_asset_paths(&manifest)?;
        let path_of = |role: &str| -> Result<std::path::PathBuf, InferenceError> {
            asset_paths
                .iter()
                .find(|(asset_role, _)| asset_role.as_str() == role)
                .map(|(_, path)| path.clone())
                .ok_or_else(|| {
                    InferenceError::InvalidManifest(format!("missing asset role {role}"))
                })
        };
        let load = |backend: &BackendId, depth: usize| -> Result<BackendHandle, InferenceError> {
            self.factory
                .create(&ocrx_inference_api::RuntimeLoadRequest {
                    model_path: path_of("model")?,
                    mmproj_path: path_of("mmproj")?,
                    device: backend.clone(),
                    context_size: request.context_size,
                    image_budget: request.image_budget,
                    batch_depth: depth,
                })
        };
        // Test seam (upstream contract, main 1991-2003): when the env is set,
        // the GPU load ATTEMPT ITSELF fails deterministically so the code
        // below flows through the real Err(gpu_error) -> CPU load -> warning
        // branch exactly as it would for a real GPU init failure (skipping
        // ahead would bypass the warning, the identity rebuild, and the
        // depth retier).
        let gpu_attempt = if actual_backend.as_str() != "cpu"
            && std::env::var("OCRX_E2E_FORCE_RUNTIME_FALLBACK").as_deref() == Ok("1")
        {
            Err(InferenceError::RuntimeInitialization(
                "test seam: forced GPU load failure".to_owned(),
            ))
        } else {
            load(&actual_backend, batch_depth)
        };
        let handle = match gpu_attempt {
            Ok(handle) => handle,
            // N9: the fallback rides the AUTO path only; an explicit device
            // falls through to the loud `Err(error)` arm below.
            Err(InferenceError::RuntimeInitialization(error))
                if fallback_to_cpu_allowed(&request.requested_device, &actual_backend) =>
            {
                // GPU→CPU fallback: actual identity and report must say CPU,
                // and the batch depth re-selects to the floor (16→8).
                warnings.push(format!(
                    "gpu initialization failed ({error}); fell back to cpu"
                ));
                actual_backend = BackendId::new("cpu").expect("cpu is valid");
                batch_depth = self
                    .devices
                    .window_depth(None)
                    .min(batch_depth_floor_for(&manifest.adapter_binding.adapter));
                load(&actual_backend, batch_depth)?
            }
            Err(error) => return Err(error),
        };
        // 6. Identity: actual backend + actual batch depth + platform
        // decode generation + display metadata from the resolved manifest.
        // The adapter identity comes from the manifest binding (O3-T12),
        // matching the adapter instance that serves the session.
        let adapter = adapter_for(&manifest)?;
        let identity = ocrx_inference_api::InferenceIdentity {
            model: Self::model_identity(&request.model, &manifest)?,
            runtime: handle.runtime.clone(),
            adapter: adapter.identity().clone(),
            backend: actual_backend,
            decode_generation: DECODE_GENERATION,
            batch_depth,
            display: Self::display_meta(&manifest),
        };
        let requested = requested_backend;
        let session = InferenceSessionImpl {
            backend: handle.backend,
            adapter,
            identity,
        };
        Ok(PreparedInference {
            session: Box::new(session),
            requested_backend: requested,
            warnings,
        })
    }

    /// Decode generation static query (D-15): the platform constant, never
    /// touching assets or runtimes.
    fn decode_generation(&self) -> u32 {
        DECODE_GENERATION
    }

    /// Static capability query: the profile of the registered adapter — the
    /// adapter instance is the single source, so this can never disagree
    /// with the session the same adapter serves.
    ///
    /// # Errors
    ///
    /// [`InferenceError::InvalidManifest`] for an unregistered adapter.
    fn capability(
        &self,
        adapter: &AdapterId,
    ) -> Result<ocrx_inference_api::CapabilityProfile, InferenceError> {
        capability_of(adapter)
    }

    /// Read-only static identity (RBLK-4): catalog resolution (auto via the
    /// frozen memory rule — probing is the only device work here), built-in
    /// manifest per-asset metadata, and registry binding values. No asset
    /// file verification, no installation, no runtime creation, no device
    /// initialization.
    ///
    /// # Errors
    ///
    /// [`InferenceError::UnsupportedModel`]/[`InferenceError::UnsupportedProfile`].
    fn static_identity(
        &self,
        model: &ModelId,
        requested_profile: &str,
    ) -> Result<StaticInferenceIdentity, InferenceError> {
        // Resource probing serves only the auto recommendation (RBLK-4).
        let snapshot = self.devices.snapshot();
        let profile = self
            .manager
            .resolve_profile(model, requested_profile, snapshot.memory_gb)?;
        let manifest = self.manager.manifest(model, &profile)?;
        Ok(StaticInferenceIdentity {
            model: Self::model_identity(model, &manifest)?,
            runtime: registry::runtime_identity(),
            // O3-T12/D-16: the adapter identity keys off the manifest's
            // adapter binding (the same mapping the binding check uses —
            // the pre-compare can never disagree with the binding gate
            // about which adapter serves a model).
            adapter: registry::adapter_identity_for_adapter(&manifest.adapter_binding.adapter)?,
            decode_generation: DECODE_GENERATION,
        })
    }
}

/// The per-ADAPTER window-depth floor (O3-T26 production finding; D-6
/// adapter-keyed derivation): the qwen35 architecture is a hybrid
/// attention+SSM model whose multi-slot window decode is unsafe on the
/// frozen pin — batched slots intermittently produce empty generations,
/// while single-stream decode is byte-stable. The ovisocr3 adapter
/// therefore runs with a serial floor (window of 1); ovisocr2 has no floor
/// and keeps its device-tiered depth unchanged. User models inherit the
/// floor of their DECLARED adapter (custom-ocr-model requirement §9.1).
#[must_use]
fn batch_depth_floor_for(adapter: &AdapterId) -> usize {
    match adapter.as_str() {
        "ovisocr3" => 1,
        _ => usize::MAX,
    }
}

/// The protocol adapter for one resolved manifest (O3-T12: the read points
/// — session construction and the session identity — all derive from the
/// manifest's adapter binding instead of a single hardcoded adapter).
///
/// # Errors
///
/// [`InferenceError::InvalidManifest`] when the manifest names an adapter
/// the platform does not register.
fn adapter_for(manifest: &ModelManifest) -> Result<Box<dyn ProtocolAdapter>, InferenceError> {
    adapter_for_id(&manifest.adapter_binding.adapter)
}

/// The registered protocol adapter for one adapter id.
///
/// # Errors
///
/// [`InferenceError::InvalidManifest`] when the id names an adapter the
/// platform does not register.
fn adapter_for_id(adapter: &AdapterId) -> Result<Box<dyn ProtocolAdapter>, InferenceError> {
    match adapter.as_str() {
        "ovisocr2" => Ok(Box::new(ocrx_ovisocr2::adapter::OvisProtocolAdapter::new())),
        "ovisocr3" => Ok(Box::new(ocrx_ovisocr3::adapter::OvisProtocolAdapter::new())),
        "paddleocr-vl" => Ok(Box::new(
            ocrx_paddleocrvl::adapter::PaddleVLProtocolAdapter::new(),
        )),
        other => Err(InferenceError::InvalidManifest(format!(
            "no registered protocol adapter for {other}"
        ))),
    }
}

/// The capability profile one registered adapter declares (region-native
/// pipeline plan §3.3) — read from the adapter instance itself.
///
/// # Errors
///
/// [`InferenceError::InvalidManifest`] for an unregistered adapter.
pub fn capability_of(
    adapter: &AdapterId,
) -> Result<ocrx_inference_api::CapabilityProfile, InferenceError> {
    Ok(adapter_for_id(adapter)?.capability())
}

/// One bound session (plan §3.3): created once per scan invocation, serving
/// many requests; each submit is encode → generate → decode. Telemetry and
/// step profile proxy the backend without double accumulation.
pub struct InferenceSessionImpl {
    backend: Box<dyn ocrx_inference_api::RuntimeBackend>,
    adapter: Box<dyn ProtocolAdapter>,
    identity: ocrx_inference_api::InferenceIdentity,
}

impl InferenceSession for InferenceSessionImpl {
    fn identity(&self) -> &ocrx_inference_api::InferenceIdentity {
        &self.identity
    }

    fn telemetry(&self) -> RuntimeTelemetry {
        self.backend.telemetry()
    }

    fn step_profile(&self) -> Option<StepProfile> {
        self.backend.step_profile()
    }

    /// Submits one task.
    ///
    /// # Errors
    ///
    /// Encode/decode categories from the adapter, execution/cancel from the
    /// backend.
    fn submit(
        &mut self,
        request: TaskRequest,
        cancellation: &CancellationToken,
        progress: &mut dyn FnMut(GenerationProgress),
    ) -> Result<TaskResponse, InferenceError> {
        let encoded = self.adapter.encode(request)?;
        let output = self.backend.generate(encoded, cancellation, progress)?;
        self.adapter.decode(output)
    }

    /// Window entry (P4.2 §⑤): encodes every request, submits the true
    /// multi-slot batch, and decodes slot-ordered results. A batch-level
    /// [`InferenceError::WindowFailed`] fills every entry; per-slot failures
    /// stay per-slot.
    fn submit_window(
        &mut self,
        requests: Vec<TaskRequest>,
        cancellation: &CancellationToken,
        progress: &mut dyn FnMut(usize, GenerationProgress),
    ) -> Vec<Result<TaskResponse, InferenceError>> {
        // Encode everything first: an invalid task means the window never
        // started, so every slot fails with that category (mirrors the
        // backend's whole-window behavior for pre-decode validation).
        let total = requests.len();
        let mut encoded = Vec::with_capacity(total);
        for request in requests {
            match self.adapter.encode(request) {
                Ok(task) => encoded.push(task),
                Err(error) => {
                    return std::iter::repeat_n(Err(error), total).collect();
                }
            }
        }
        let outputs = self
            .backend
            .generate_window(encoded, cancellation, progress);
        outputs
            .into_iter()
            .map(|result| result.and_then(|output| self.adapter.decode(output)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::FakeSystemProbe;
    use ocrx_inference_api::{
        DecodeEcho, EncodedTask, GenerationParams, ImageBudget, ImageInput, InstallPolicy,
        ModelManifest, NativeFinishReason, NonInteractive, RuntimeBackend, TokenUsage,
    };
    use ocrx_runtime::FakeRuntimeBackend;
    use std::sync::{Arc, Mutex};

    /// A `RuntimeBackend` sharing one programmable fake behind a mutex, so
    /// tests can push responses after the session was created.
    struct SharedFake(Arc<Mutex<FakeRuntimeBackend>>);

    impl RuntimeBackend for SharedFake {
        fn generate(
            &mut self,
            task: EncodedTask,
            cancellation: &CancellationToken,
            progress: &mut dyn FnMut(GenerationProgress),
        ) -> Result<ocrx_inference_api::BackendOutput, InferenceError> {
            self.0
                .lock()
                .unwrap()
                .generate(task, cancellation, progress)
        }

        fn generate_window(
            &mut self,
            tasks: Vec<EncodedTask>,
            cancellation: &CancellationToken,
            progress: &mut dyn FnMut(usize, GenerationProgress),
        ) -> Vec<Result<ocrx_inference_api::BackendOutput, InferenceError>> {
            self.0
                .lock()
                .unwrap()
                .generate_window(tasks, cancellation, progress)
        }

        fn telemetry(&self) -> RuntimeTelemetry {
            self.0.lock().unwrap().telemetry()
        }

        fn step_profile(&self) -> Option<StepProfile> {
            self.0.lock().unwrap().step_profile()
        }
    }

    #[derive(Clone, Default)]
    struct FakeFactory {
        backend: Arc<Mutex<FakeRuntimeBackend>>,
    }

    impl ocrx_inference_api::RuntimeFactory for FakeFactory {
        fn create(
            &self,
            _request: &ocrx_inference_api::RuntimeLoadRequest,
        ) -> Result<BackendHandle, InferenceError> {
            Ok(BackendHandle {
                backend: Box::new(SharedFake(Arc::clone(&self.backend))),
                runtime: registry::runtime_identity(),
                backend_id: BackendId::new("cpu").unwrap(),
                image_token_limit: 1024,
            })
        }
    }

    fn service_with(
        backend: Arc<Mutex<FakeRuntimeBackend>>,
        probe: FakeSystemProbe,
    ) -> (InferenceServiceImpl, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "ocrx-inference-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        let manager = ModelManagerImpl::new(
            root.clone(),
            Box::new(registry::RegistryVerifier),
            Box::new(ocrx_models::FakeTransport::new()),
            None,
        );
        let devices = DeviceManagerImpl::new(Box::new(probe), None, root.clone());
        (
            InferenceServiceImpl::new(manager, devices, Box::new(FakeFactory { backend })),
            root,
        )
    }

    fn prepare_request() -> PrepareRequest {
        PrepareRequest {
            model: ModelId::new("ovisocr2").unwrap(),
            requested_profile: "compact".to_owned(),
            requested_device: "cpu".to_owned(),
            image_budget: ImageBudget::Fixed(1024),
            context_size: 20_480,
            install: InstallPolicy {
                offline: true,
                non_interactive: true,
                license_accepted: false,
            },
        }
    }

    fn task() -> TaskRequest {
        TaskRequest::new(
            "scan prompt",
            vec![ImageInput::new("img", 1, 1, vec![1, 2, 3]).unwrap()],
            GenerationParams {
                max_output_tokens: 64,
                temperature_milli: 0,
                thinking: false,
            },
        )
        .unwrap()
    }

    fn identity() -> ocrx_inference_api::InferenceIdentity {
        ocrx_inference_api::InferenceIdentity {
            model: ModelIdentity::new(
                ModelId::new("ovisocr2").unwrap(),
                ocrx_inference_api::ProfileId::new("compact").unwrap(),
                "rev",
                vec![],
            )
            .unwrap(),
            runtime: registry::runtime_identity(),
            adapter: registry::adapter_identity(),
            backend: BackendId::new("cpu").unwrap(),
            decode_generation: DECODE_GENERATION,
            batch_depth: 8,
            display: ModelDisplayMeta {
                display_name: "OvisOCR2".into(),
                family: "Ovis".into(),
                quantization: "Q4_K_M".into(),
            },
        }
    }

    fn session_with(backend: FakeRuntimeBackend) -> InferenceSessionImpl {
        InferenceSessionImpl {
            backend: Box::new(backend),
            adapter: Box::new(ocrx_ovisocr2::adapter::OvisProtocolAdapter::new()),
            identity: identity(),
        }
    }

    #[test]
    fn gpu_load_failure_fallback_is_an_auto_path_only() {
        // N9 (npm-primary-distribution v0.3 §5.6): a GPU initialization
        // failure falls back to CPU only when the user asked for `auto`;
        // an explicit device keeps its loud failure.
        let vulkan = BackendId::new("vulkan").unwrap();
        let cpu = BackendId::new("cpu").unwrap();
        assert!(fallback_to_cpu_allowed("auto", &vulkan));
        assert!(
            !fallback_to_cpu_allowed("auto", &cpu),
            "cpu never falls back"
        );
        assert!(
            !fallback_to_cpu_allowed("vulkan", &vulkan),
            "an explicit device keeps the diagnosable failure (N9)"
        );
        assert!(!fallback_to_cpu_allowed("cuda", &vulkan));
    }

    #[test]
    #[ignore = "env-gated: OCRX_E2E_MODEL=1 with the real ovisocr3 assets installed"]
    fn real_prepare_binds_the_ovisocr3_session_identity_and_adapter() {
        // O3-T12/T14 real evidence: prepare over the installed ovisocr3
        // assets produces a session whose identity (and decode behavior)
        // is the ovisocr3 adapter pair — the full static/session/checkpoint
        // three-read-point agreement (C14).
        if std::env::var_os("OCRX_E2E_MODEL").is_none() {
            eprintln!("skipped: set OCRX_E2E_MODEL=1");
            return;
        }
        let cache_root = ocrx_models::default_cache_root();
        let manager = ModelManagerImpl::new(
            cache_root,
            Box::new(registry::RegistryVerifier),
            Box::new(ocrx_models::CurlTransport),
            None,
        );
        let devices = DeviceManagerImpl::new(
            Box::new(FakeSystemProbe::default()),
            None,
            std::env::temp_dir(),
        );
        let mut service =
            InferenceServiceImpl::new(manager, devices, Box::new(FakeFactory::default()));
        let mut interaction = NonInteractive;
        let prepared = service
            .prepare(
                PrepareRequest {
                    model: ModelId::new("ovisocr3").unwrap(),
                    requested_profile: "quality".to_owned(),
                    requested_device: "cpu".to_owned(),
                    image_budget: ImageBudget::Fixed(1024),
                    context_size: 20_480,
                    install: InstallPolicy {
                        offline: true,
                        non_interactive: true,
                        license_accepted: false,
                    },
                },
                &mut interaction,
            )
            .expect("installed ovisocr3 assets must prepare offline");
        let identity = prepared.session.identity();
        assert_eq!(identity.model.model.as_str(), "ovisocr3");
        assert_eq!(identity.model.profile.as_str(), "quality");
        assert_eq!(identity.adapter.adapter.as_str(), "ovisocr3");
        assert_eq!(identity.adapter.version, "0.1.0");
        // One submit rides the ovisocr3 adapter decode path end to end.
        let mut session = prepared.session;
        let response = session
            .submit(
                TaskRequest::new(
                    "probe",
                    vec![ImageInput::new("img", 1, 1, vec![3; 3]).unwrap()],
                    GenerationParams {
                        max_output_tokens: 16,
                        temperature_milli: 0,
                        thinking: false,
                    },
                )
                .unwrap(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .expect("fake backend serves the task");
        assert_eq!(response.think_blocks_stripped, 0);
    }

    #[test]
    fn prepare_offline_without_assets_fails_before_creating_a_session() {
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (mut service, root) = service_with(backend, FakeSystemProbe::default());
        let mut interaction = NonInteractive;
        let error = match service.prepare(prepare_request(), &mut interaction) {
            Err(error) => error,
            Ok(_) => panic!("prepare must fail without assets"),
        };
        assert!(matches!(
            error,
            InferenceError::Offline | InferenceError::MissingAsset(_)
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn batch_depth_floor_is_per_adapter() {
        // O3-T26 production finding + D-6 adapter-keyed derivation: the
        // hybrid-SSM qwen35 architecture (ovisocr3 adapter) runs with a
        // serial window floor (1) — multi-slot batch decode is unsafe on
        // the frozen pin; ovisocr2 keeps the device tier (no floor). A
        // user model inherits its DECLARED adapter's floor.
        assert_eq!(
            batch_depth_floor_for(&AdapterId::new("ovisocr3").unwrap()),
            1
        );
        assert_eq!(
            batch_depth_floor_for(&AdapterId::new("ovisocr2").unwrap()),
            usize::MAX
        );
        assert_eq!(
            batch_depth_floor_for(&AdapterId::new("future-arch").unwrap()),
            usize::MAX
        );
    }

    #[test]
    fn prepare_reaches_the_asset_gate_for_both_registered_models() {
        // O3-T14 matrix (fake): with the binding gate now per-model (T10),
        // both models traverse profile resolution, manifest + binding, and
        // device selection, then fail at the asset gate in an empty cache —
        // proving the whole pre-asset chain is model-agnostic.
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (mut service, root) = service_with(backend, FakeSystemProbe::default());
        for (model, profile) in [("ovisocr2", "compact"), ("ovisocr3", "quality")] {
            let mut interaction = NonInteractive;
            let error = match service.prepare(
                PrepareRequest {
                    model: ModelId::new(model).unwrap(),
                    requested_profile: profile.to_owned(),
                    requested_device: "cpu".to_owned(),
                    image_budget: ImageBudget::Fixed(1024),
                    context_size: 20_480,
                    install: InstallPolicy {
                        offline: true,
                        non_interactive: true,
                        license_accepted: false,
                    },
                },
                &mut interaction,
            ) {
                Err(error) => error,
                Ok(_) => panic!("{model} must fail without assets"),
            };
            assert!(
                matches!(
                    error,
                    InferenceError::Offline | InferenceError::MissingAsset(_)
                ),
                "{model}: unexpected error {error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_fails_loudly_for_unknown_models() {
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (mut service, root) = service_with(backend, FakeSystemProbe::default());
        let mut request = prepare_request();
        request.model = ModelId::new("qwen3.8").unwrap();
        let mut interaction = NonInteractive;
        assert!(
            service.prepare(request, &mut interaction).is_err(),
            "expected unsupported model to be rejected"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn session_serves_many_submits_with_cumulative_telemetry() {
        let mut backend = FakeRuntimeBackend::new();
        backend.push_eos("first");
        backend.push_eos("second");
        let mut session = session_with(backend);
        let first = session
            .submit(task(), &CancellationToken::new(), &mut |_| {})
            .unwrap();
        let second = session
            .submit(task(), &CancellationToken::new(), &mut |_| {})
            .unwrap();
        assert_eq!(first.text, "first");
        assert_eq!(second.text, "second");
        assert_eq!(session.telemetry().generated_tokens, 2);
        assert_eq!(session.identity().backend.as_str(), "cpu");
        assert_eq!(session.identity().batch_depth, 8);
        assert_eq!(session.identity().decode_generation, DECODE_GENERATION);
        assert_eq!(session.identity().display.display_name, "OvisOCR2");
    }

    #[test]
    fn submit_window_maps_batch_failures_to_every_entry() {
        let mut backend = FakeRuntimeBackend::new();
        backend.fail_windows_with(InferenceError::WindowFailed("overflow".into()));
        let mut session = session_with(backend);
        let results = session.submit_window(
            vec![task(), task(), task()],
            &CancellationToken::new(),
            &mut |_, _| {},
        );
        assert_eq!(results.len(), 3);
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Err(InferenceError::WindowFailed(_))))
        );
    }

    #[test]
    fn session_decode_echo_passes_the_backend_receipt_through() {
        let mut backend = FakeRuntimeBackend::new();
        backend.push_eos("x");
        backend.set_divergent_echo(DecodeEcho {
            image_tokens: Some(2048),
            sampling: None,
        });
        let mut session = session_with(backend);
        let response = session
            .submit(task(), &CancellationToken::new(), &mut |_| {})
            .unwrap();
        assert_eq!(response.decode_echo.image_tokens, Some(2048));
    }

    #[test]
    fn session_preserves_per_slot_failures_in_windows() {
        let mut backend = FakeRuntimeBackend::new();
        backend.push_eos("ok");
        backend.push_error(InferenceError::BackendExecution("slot fail".into()));
        let mut session = session_with(backend);
        let results = session.submit_window(
            vec![task(), task()],
            &CancellationToken::new(),
            &mut |_, _| {},
        );
        assert!(results[0].is_ok());
        assert!(matches!(
            results[1],
            Err(InferenceError::BackendExecution(_))
        ));
    }

    #[test]
    fn adapter_for_dispatches_by_the_manifest_binding() {
        // O3-T12: the adapter instance and identity follow the manifest's
        // adapter binding — one dispatch for every read point.
        let ovisocr2 = crate::builtin_test_manifest();
        let adapter = adapter_for(&ovisocr2).unwrap();
        assert_eq!(adapter.identity().adapter.as_str(), "ovisocr2");
        assert_eq!(adapter.identity().version, "0.1.0");
        let ovisocr3 = ocrx_models::builtin::ovisocr3::ovisocr3_manifest("quality").unwrap();
        let adapter = adapter_for(&ovisocr3).unwrap();
        assert_eq!(adapter.identity().adapter.as_str(), "ovisocr3");
        assert_eq!(adapter.identity().version, "0.1.0");
        // An unregistered adapter binding is a manifest error.
        let mut unknown = crate::builtin_test_manifest();
        unknown.adapter_binding.adapter = ocrx_inference_api::AdapterId::new("qwen").unwrap();
        assert!(matches!(
            adapter_for(&unknown),
            Err(InferenceError::InvalidManifest(_))
        ));
    }

    #[test]
    fn static_identity_resolves_the_per_model_adapter() {
        // C14 prerequisite: the static (pre-compare) identity names the
        // model's own adapter for both registered models.
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (service, root) = service_with(backend, FakeSystemProbe::default());
        let ovisocr2 = service
            .static_identity(&ModelId::new("ovisocr2").unwrap(), "auto")
            .unwrap();
        assert_eq!(ovisocr2.adapter.adapter.as_str(), "ovisocr2");
        let ovisocr3 = service
            .static_identity(&ModelId::new("ovisocr3").unwrap(), "auto")
            .unwrap();
        assert_eq!(ovisocr3.adapter.adapter.as_str(), "ovisocr3");
        assert_eq!(ovisocr3.adapter.version, "0.1.0");
        // The model side of the static identity resolves over the single
        // rung set.
        assert_eq!(ovisocr3.model.profile.as_str(), "quality");
        assert_eq!(ovisocr3.decode_generation, DECODE_GENERATION);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn d50_matrix_static_identity_5_6_7_8_gib() {
        // D-50 v1.2 service face. The scan path resolves the cross-model
        // fallback at the CLI entry (resolve_implicit_default_selection),
        // so the service only ever sees an EXPLICIT (model, profile) —
        // these assertions pin that face per memory tier:
        //   ovisocr3 + auto is FROZEN to quality at every tier >= 6 GiB
        //   (single-rung ladder; explicit never crosses models), and
        //   <6 GiB keeps the frozen floor error.
        //   ovisocr2 + auto (the fallback target) resolves balanced in the
        //   whole 6-8 GiB band.
        for memory_gb in [6_u64, 7, 8, 16, 64] {
            let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
            let (service, root) = service_with(
                backend,
                FakeSystemProbe {
                    memory_gb: Some(memory_gb),
                    ..FakeSystemProbe::default()
                },
            );
            let statik = service
                .static_identity(&ModelId::new("ovisocr3").unwrap(), "auto")
                .unwrap();
            assert_eq!(statik.model.model.as_str(), "ovisocr3", "model frozen");
            assert_eq!(statik.model.profile.as_str(), "quality", "{memory_gb} GiB");
            assert_eq!(statik.adapter.adapter.as_str(), "ovisocr3");
            let _ = std::fs::remove_dir_all(root);
        }
        for memory_gb in [6_u64, 7] {
            let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
            let (service, root) = service_with(
                backend,
                FakeSystemProbe {
                    memory_gb: Some(memory_gb),
                    ..FakeSystemProbe::default()
                },
            );
            // The fallback target is ready: the scan passes the RESOLVED
            // explicit profile (ovisocr2, balanced) — the service's own
            // auto ladder (compact at <12 GiB) is never in this path.
            let statik = service
                .static_identity(&ModelId::new("ovisocr2").unwrap(), "balanced")
                .unwrap();
            assert_eq!(statik.model.model.as_str(), "ovisocr2");
            assert_eq!(statik.model.profile.as_str(), "balanced", "{memory_gb} GiB");
            let _ = std::fs::remove_dir_all(root);
        }
        // <6 GiB: the frozen floor error (no install, no load).
        for memory_gb in [4_u64, 5] {
            let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
            let (service, root) = service_with(
                backend,
                FakeSystemProbe {
                    memory_gb: Some(memory_gb),
                    ..FakeSystemProbe::default()
                },
            );
            let error = service
                .static_identity(&ModelId::new("ovisocr3").unwrap(), "auto")
                .unwrap_err();
            assert!(
                error.to_string().contains("6 GiB"),
                "{memory_gb} GiB must hit the floor: {error}"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    fn static_identity_resolves_auto_and_carries_the_registry_values() {
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (service, root) = service_with(backend, FakeSystemProbe::default());
        let statik = service
            .static_identity(&ModelId::new("ovisocr2").unwrap(), "auto")
            .unwrap();
        // The fake probe defaults to 16 GiB -> balanced per the frozen ladder.
        assert_eq!(statik.model.profile.as_str(), "balanced");
        assert_eq!(statik.runtime.runtime.as_str(), "llama.cpp");
        assert_eq!(statik.runtime.wrapper_version, "0.1.161");
        assert_eq!(statik.adapter.adapter.as_str(), "ovisocr2");
        assert_eq!(statik.decode_generation, DECODE_GENERATION);
        // No backend/batch depth/display in the static subset (RBLK-7).
        let json = serde_json::to_string(&statik).unwrap();
        assert!(!json.contains("\"backend\""));
        assert!(!json.contains("batch_depth"));
        assert!(!json.contains("display"));
        assert_eq!(service.decode_generation(), DECODE_GENERATION);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn capability_comes_from_the_registered_adapter() {
        let backend = Arc::new(Mutex::new(FakeRuntimeBackend::new()));
        let (service, root) = service_with(backend, FakeSystemProbe::default());
        // Ovis adapters declare nothing beyond the whole-page default.
        for adapter in ["ovisocr2", "ovisocr3"] {
            let adapter = AdapterId::new(adapter).unwrap();
            assert_eq!(
                service.capability(&adapter),
                Ok(ocrx_inference_api::CapabilityProfile::default())
            );
            assert_eq!(
                capability_of(&adapter),
                Ok(ocrx_inference_api::CapabilityProfile::default())
            );
        }
        // paddleocr-vl declares its region tasks and the projector range.
        let paddle = AdapterId::new("paddleocr-vl").unwrap();
        let profile = service.capability(&paddle).unwrap();
        assert_eq!(profile, ocrx_paddleocrvl::capability());
        assert!(profile.supports_region_native());
        assert_eq!(
            profile.image_budget,
            Some(ImageBudget::Range {
                min_tokens: 144,
                max_tokens: 1280
            })
        );
        // An unregistered adapter has no profile.
        assert!(matches!(
            capability_of(&AdapterId::new("qwen3-vl").unwrap()),
            Err(InferenceError::InvalidManifest(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    // Keep the unused-import set minimal while later tasks land.
    #[allow(dead_code)]
    fn _unused(_: ModelManifest, _: NativeFinishReason, _: TokenUsage) {}
}
