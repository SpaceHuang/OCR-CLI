//! Scan application (plan §4.1/§8.10, T052): the library entry for full
//! PDF document scans over the public inference API. It prints nothing,
//! exits no process, and installs no signal handler — the CLI subscribes
//! to [`ScanEvent`]s and maps the outcome to reports and exit codes.
//!
//! Flow per document (plan §6.3): preflight → page analysis → resume
//! classification (two-phase OCR protocol) → native-first phase → empty
//! pages → final OCR queue → on-demand prepare (once per invocation,
//! shared across documents) → windowed OCR with the frozen ladder →
//! merge/routing/result. Native-only and fully-reused documents never
//! prepare (zero model load, RBLK-8).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ocrx_core::{PageClassification, PageType, PdfReasonCode, ProcessingMethod, QualityTier};
use ocrx_inference_api::{
    AdapterId, InferenceService, InstallPolicy, PrepareRequest, StaticInferenceIdentity,
};
use ocrx_output::{
    PageIncomplete, PageMarkdown, PdfIdentity, ScanCompatibility, ScanOcrSide, ScanRoute,
    V6Checkpoint, V6Status, collect_page_markdowns, commit_native_page_v6, commit_pending_ocr_v6,
    finalize_document,
};
use ocrx_pdf::NativePage;
use ocrx_primitives::CancellationToken;

use crate::native::{run_native_first_phase, service_pages_from_ocr_queue};
use crate::plan::{planned_ocr_pages, validate_numeric_options};
use crate::report::write_routing_checkpoint_sidecars_with_states;
use crate::resume::{PageDisposition, ResumeContext, classify};
use crate::state::{JobSummary, OcrQueuePage, PageDiagnostic, PageStatus, merge_ocr_queue};
use crate::window::{PageRenderer, WindowConfig, run_pages_with_session, write_pending_ocr};

/// PDF facts the application needs (plan §6.3 steps 1–2). The production
/// implementation routes through the PdfiumOwner; tests inject fakes.
pub trait PdfDocumentAccess {
    /// Marks a document scheduling boundary (X1 protocol ③/④): issued once
    /// per document BEFORE any page work, including the first document —
    /// an owner-backed implementation swaps the active document there
    /// (prefetch cache cleared, `next_prefetch` reset), mirroring the
    /// baseline switch-at-every-boundary protocol.
    fn begin_document(&mut self, _input: &Path) {}

    /// Page count (fails for missing/corrupt/encrypted PDFs).
    ///
    /// # Errors
    ///
    /// I/O-class failure with the PDF reason.
    fn page_count(&mut self, input: &Path) -> std::io::Result<usize>;

    /// Classifies the selected pages.
    ///
    /// # Errors
    ///
    /// Analysis failure.
    fn analyze(
        &mut self,
        input: &Path,
        pages: &[usize],
        tier: QualityTier,
    ) -> std::io::Result<Vec<PageClassification>>;

    /// Extracts one page's native text candidate.
    ///
    /// # Errors
    ///
    /// Extraction failure.
    fn extract_native(&mut self, page: u32) -> std::io::Result<NativePage>;
}

/// One document's per-scan options (frozen defaults resolved by the CLI).
/// M4.3 P2b-2 (D-71): the armed structure engine. Explicit `on` is EAGER
/// (startup failure = D-63 (2) hard error); the default best-effort mode is
/// LAZY (spawn at the first trigger region; zero-trigger documents never
/// start the engine process).
enum StructureEngineHandle {
    Eager(crate::structure_engine::StructureEngineClient),
    Lazy(crate::structure_engine::LazyStructureEngine),
}

impl StructureEngineHandle {
    /// The hello identity — always present for the eager arm, only AFTER
    /// the first trigger for the lazy arm (None = unprobed).
    fn hello_identity(&self) -> Option<&crate::structure_engine::EngineIdentity> {
        match self {
            StructureEngineHandle::Eager(client) => Some(client.identity()),
            StructureEngineHandle::Lazy(lazy) => lazy.identity(),
        }
    }
}

impl crate::structure_engine::StructureTableEngine for StructureEngineHandle {
    fn recognize(
        &mut self,
        png: &[u8],
        page: u32,
        ordinal: usize,
    ) -> Result<crate::structure_engine::StructureOutcome, crate::structure_engine::EngineErrorKind>
    {
        match self {
            StructureEngineHandle::Eager(client) => client.recognize(png, page, ordinal),
            StructureEngineHandle::Lazy(lazy) => lazy.recognize(png, page, ordinal),
        }
    }
}

/// One document's per-scan options (frozen defaults resolved by the CLI).
#[derive(Debug, Clone)]
// M4.3/D-71 added the 4th bool (structure_strict) — the switch matrix here
// mirrors the CLI surface 1:1; a state-machine refactor is out of scope.
#[allow(clippy::struct_excessive_bools)]
pub struct DocumentOptions {
    pub pdf_mode: String,
    pub quality_tier: String,
    pub dpi: u32,
    pub max_image_tokens: u32,
    pub max_output_tokens: u32,
    pub context_size: u32,
    pub resume: bool,
    pub keep_pages: bool,
    /// `--column-split-retry` gate (default on).
    pub column_split_retry: bool,
    /// Selected pages; `None` = all.
    pub pages: Option<Vec<usize>>,
    /// Model/profile/device request strings (`auto` allowed).
    pub requested_profile: String,
    pub requested_device: String,
    /// O3-T16: the requested model id ("ovisocr2" default — the frozen
    /// default face; "ovisocr3" rides the CLI gate open in the same task).
    pub model: String,
    /// D-6 adapter-keyed derivation (custom-model requirement §9.1): the
    /// protocol adapter the requested model binds to (CLI-resolved through
    /// the layered catalog). Execution semantics — prompt pack, ladder —
    /// key off THIS id; scan never resolves user registries itself.
    pub adapter: String,
    pub install: InstallPolicy,
    /// R2.5: the table-reread configuration (Some = `--table-reread on`
    /// with the layout model resolved through the R2.0 manifest chain).
    pub reread: Option<crate::compatibility::RereadOptions>,
    /// M4.2/D-64: `--table-structure-reread on` — the F6 SLANet arm. Some =
    /// the resolved layout identity + regions path (validated symmetrically
    /// with the old flag by the CLI); the engine spawns at document start
    /// (D-59, before any page product) and its verified handshake identity
    /// enters the compatibility.
    pub structure_reread: Option<crate::compatibility::RereadOptions>,
    /// M4.3/D-71: explicit `on` = strict (spawn failure = hard error,
    /// D-63 (2)); best-effort (default flip) degrades the document to off
    /// with a warning instead.
    pub structure_strict: bool,
    /// Table-routing arm (paddleocr-vl route-B layout -> region -> tag
    /// routing). `Some` = armed: the CLI resolved the ONNX layout manifest,
    /// verified the cached asset, and carried the detector path. `None` =
    /// disarmed (the byte-identical no-routing path).
    pub table_routing: Option<TableRoutingSetup>,
    /// Region-native pipeline plan D-1: `--page-pipeline auto|whole-page|
    /// region-native` (default `auto` = the adapter's declared default page
    /// mode). Resolved against the adapter's capability profile at document
    /// start; `region-native` on an adapter without region tasks is a usage
    /// error.
    pub page_pipeline: ocrx_inference_api::PagePipelineSelector,
    /// The resolved region-native setup (`Some` = the CLI resolved the ONNX
    /// layout manifest for the effective region-native pipeline and carried
    /// the detector path). `None` on the whole-page path.
    pub region_native: Option<RegionNativeSetup>,
}

/// The resolved table-routing setup carried from the CLI into the scan
/// (`DocumentOptions.table_routing`).
#[derive(Debug, Clone)]
pub struct TableRoutingSetup {
    /// Route-B layout identity (model id + asset sha) for the
    /// compatibility record and resume pre-compare.
    pub identity: crate::compatibility::RereadOptions,
    /// The verified cached `layout.onnx` path.
    pub model_path: std::path::PathBuf,
    /// Detection confidence threshold (manifest runtime `conf`).
    pub conf: f64,
}

/// The resolved region-native setup carried from the CLI into the scan
/// (`DocumentOptions.region_native`): the layout detector that finds the
/// regions, with its identity for the page-pipeline record (D-8) and the
/// manifest's post-processing section (D-2).
#[derive(Debug, Clone)]
pub struct RegionNativeSetup {
    pub identity: crate::compatibility::RereadOptions,
    /// The verified cached `layout.onnx` path.
    pub model_path: std::path::PathBuf,
    /// The layout manifest's post-processing section: filter thresholds
    /// and class policy.
    pub postprocess: ocrx_models::layout::LayoutPostProcess,
    /// Phase 4 experiment knob (plan D-6, appendix C.14): merge adjacent
    /// same-label text regions before planning, per the official
    /// `merge_blocks`. Default OFF until a full-set arm measures it.
    pub merge_blocks: bool,
    /// The region crop rule (appendix C.15/C.17): the official truncation
    /// (`max(0, int(v))` per edge — the shipped default, +0.23 on the full
    /// set) or the simulation's +1 expansion via `OCRX_LAYOUT_CROP_RULE=d11`.
    pub official_crop: bool,
}

impl Default for DocumentOptions {
    fn default() -> Self {
        Self {
            pdf_mode: "auto".to_owned(),
            quality_tier: "l2".to_owned(),
            dpi: 300,
            max_image_tokens: 1024,
            max_output_tokens: 16_384,
            context_size: 20_480,
            resume: false,
            keep_pages: false,
            column_split_retry: true,
            pages: None,
            requested_profile: "auto".to_owned(),
            requested_device: "auto".to_owned(),
            model: "ovisocr2".to_owned(),
            adapter: "ovisocr2".to_owned(),
            install: InstallPolicy::offline(),
            reread: None,
            structure_reread: None,
            structure_strict: false,
            table_routing: None,
            page_pipeline: ocrx_inference_api::PagePipelineSelector::Auto,
            region_native: None,
        }
    }
}

/// M4.2/D-64: the reread arming state for one document invocation. The
/// provider (regions sidecar) is shared by both arms; each engine is
/// constructed only when its flag is on — an unarmed engine can never send
/// a request (off path byte-identical by construction).
pub struct RereadArms<'a> {
    pub provider: Option<&'a mut dyn crate::region_provider::RegionProvider>,
    /// OLD flag (`--table-reread on`): F1-F5 VLM reread of emitted tables.
    pub vlm_armed: bool,
    /// NEW flag (`--table-structure-reread on`): the F6 SLANet arm.
    pub structure: Option<&'a mut dyn crate::structure_engine::StructureTableEngine>,
    /// Table-routing arm (paddleocr-vl route-B layout). `None` = disarmed;
    /// armed state runs per page inside the post-decode gate.
    pub table_routing: Option<&'a mut dyn crate::ocr::table_routing::RegionSource>,
    /// Per-adapter prompt/table decoding mode for the region rescue (the
    /// detector itself — PP-DocLayoutV4 — is adapter-agnostic).
    pub region_prompts: crate::ocr::table_routing::RegionPrompts,
}

/// Progress events the CLI maps onto its Reporter contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanEvent {
    /// Document started (input, output dir).
    DocumentStarted { input: PathBuf, output: PathBuf },
    /// Analysis progress (completed/total pages).
    Analyzing { completed: u32, total: u32 },
    /// Window-loop generation heartbeat (page, tokens, elapsed seconds).
    PageProgress {
        page: u32,
        generated_tokens: u32,
        elapsed_seconds: u64,
    },
    /// Document finished with its summary.
    DocumentFinished { input: PathBuf, cancelled: bool },
}

/// One document's outcome.
#[derive(Debug, Clone)]
pub struct DocumentOutcome {
    pub input: PathBuf,
    pub output_dir: PathBuf,
    pub summary: JobSummary,
    /// Selected page numbers (the merge scope).
    pub pages: Vec<u32>,
    /// Actual backend reported for the result.json (empty when no model).
    pub backend: Option<String>,
    /// Actual inference identity (empty for zero-load scans).
    pub identity: Option<ocrx_inference_api::InferenceIdentity>,
    /// T1 per-document telemetry delta (X1: snapshot - invocation
    /// baseline); `None` when no session loaded for this document.
    pub telemetry_delta: Option<ocrx_inference_api::RuntimeTelemetry>,
    /// T1 per-document step-profile delta (same baseline rule); `None`
    /// when the channel is disabled or no session loaded.
    pub step_profile_delta: Option<ocrx_inference_api::StepProfile>,
    /// Structured failure (`kind`/`message`/`cause`) when the document
    /// aborted before producing a summary.
    pub failure: Option<DocumentFailure>,
    /// `document.md` path when the merge produced one (present + non-empty
    /// merge scope).
    pub markdown_path: Option<std::path::PathBuf>,
    /// Frozen route classification (`document_type=` value).
    pub document_type: String,
    /// Frozen routing counters (`routing_counts` in result.json).
    pub routing_counts: RoutingCounts,
    /// Final routing diagnostic JSON strings (`pdf_routing` array).
    pub pdf_routing: Vec<String>,
    /// Figure PNGs under `images/` (bbox crops only).
    pub images_count: usize,
    /// Wall time of the document run (result.json `elapsed_ms`).
    pub elapsed_ms: u128,
}

/// Frozen routing counters (result.json `routing_counts` object).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RoutingCounts {
    pub native_text: u32,
    pub ocr: u32,
    pub empty: u32,
    pub fallback: u32,
}

/// Structured document-level failure (exit-code mapping stays in the CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentFailure {
    /// Exit code per the frozen mapping (3 = input/pdf, 5 = output, …).
    pub code: u8,
    pub kind: String,
    pub message: String,
    pub cause: Option<String>,
}

/// Whole-invocation outcome (multi-input aggregation stays in the CLI).
#[derive(Debug, Clone)]
pub struct ScanOutcome {
    pub documents: Vec<DocumentOutcome>,
    pub cancelled: bool,
}

/// The application: owns no model, no renderer, no PDF handle — everything
/// arrives as ports per call. The one exception is the region-native
/// pipeline's layout source: the production factory is built in (the
/// pinned ONNX detector under the resolved manifest); tests replace it.
pub struct ScanApplication {
    layout_factory: Option<Box<dyn crate::pipeline::LayoutSourceFactory>>,
}

impl Default for ScanApplication {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ScanApplication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScanApplication")
    }
}

impl ScanApplication {
    #[must_use]
    pub fn new() -> Self {
        Self {
            layout_factory: None,
        }
    }

    /// Test seam: the layout sources the region-native pipeline runs with.
    #[cfg(test)]
    pub(crate) fn with_layout_factory(
        factory: Box<dyn crate::pipeline::LayoutSourceFactory>,
    ) -> Self {
        Self {
            layout_factory: Some(factory),
        }
    }

    fn load_layout_source(
        &mut self,
        setup: &RegionNativeSetup,
    ) -> Result<Box<dyn crate::pipeline::LayoutSource>, String> {
        use crate::pipeline::LayoutSourceFactory as _;
        match self.layout_factory.as_mut() {
            Some(factory) => factory.load(&setup.model_path, &setup.postprocess),
            None => crate::pipeline::DetectorFactory.load(&setup.model_path, &setup.postprocess),
        }
    }

    /// Runs one invocation (single input = the historical path; multiple
    /// inputs = X1 FIFO with one shared session across documents).
    ///
    /// # Errors
    ///
    /// Only infrastructure failures that abort the whole invocation
    /// surface as `Err`; per-document failures are values in
    /// [`ScanOutcome::documents`].
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        inputs: &[PathBuf],
        output_for: &dyn Fn(&Path) -> PathBuf,
        options: &DocumentOptions,
        pdf: &mut dyn PdfDocumentAccess,
        renderer: &mut dyn PageRenderer,
        service: &mut dyn InferenceService,
        commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ScanEvent),
    ) -> std::io::Result<ScanOutcome> {
        // Frozen numeric gate (D5.1) once per invocation.
        validate_numeric_options(
            Some(options.dpi),
            Some(options.max_image_tokens),
            Some(options.max_output_tokens),
            Some(options.context_size),
        )
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        let mut documents = Vec::new();
        let mut cancelled = false;
        // The shared session (X1 ModelSlot::Shared): loaded at most once for
        // the whole invocation, reused across documents.
        let mut shared: Option<PreparedRun> = None;
        let mut session: Option<Box<dyn ocrx_inference_api::InferenceSession>> = None;
        let mut identity: Option<ocrx_inference_api::InferenceIdentity> = None;
        // T1 baselines: the per-document deltas report snapshot - baseline
        // (delta_from saturates; first_token passes through).
        let mut telemetry_base = ocrx_inference_api::RuntimeTelemetry::default();
        let mut step_profile_base = ocrx_inference_api::StepProfile::default();
        for input in inputs {
            if cancellation.is_cancelled() {
                cancelled = true;
                break;
            }
            let output = output_for(input);
            emit(ScanEvent::DocumentStarted {
                input: input.clone(),
                output: output.clone(),
            });
            let outcome = self.run_document(
                input,
                &output,
                options,
                pdf,
                renderer,
                service,
                &mut session,
                &mut identity,
                &mut shared,
                commit_recorder,
                &mut telemetry_base,
                &mut step_profile_base,
                cancellation,
                emit,
            )?;
            cancelled |= outcome.summary.cancelled;
            emit(ScanEvent::DocumentFinished {
                input: input.clone(),
                cancelled: outcome.summary.cancelled,
            });
            documents.push(outcome);
        }
        Ok(ScanOutcome {
            documents,
            cancelled,
        })
    }

    /// Runs one document (plan §6.3 steps 1–7).
    ///
    /// # Errors
    ///
    /// I/O-class abort (the caller records it as a document failure).
    ///
    /// # Panics
    ///
    /// Never for well-formed inputs: all domain failures surface as
    /// [`DocumentFailure`] values; page-number conversion saturates.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::fn_params_excessive_bools)]
    #[allow(clippy::too_many_arguments)]
    pub fn run_document(
        &mut self,
        input: &Path,
        output: &Path,
        options: &DocumentOptions,
        pdf: &mut dyn PdfDocumentAccess,
        renderer: &mut dyn PageRenderer,
        service: &mut dyn InferenceService,
        session: &mut Option<Box<dyn ocrx_inference_api::InferenceSession>>,
        identity: &mut Option<ocrx_inference_api::InferenceIdentity>,
        shared_prepared: &mut Option<PreparedRun>,
        commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
        telemetry_base: &mut ocrx_inference_api::RuntimeTelemetry,
        step_profile_base: &mut ocrx_inference_api::StepProfile,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ScanEvent),
    ) -> std::io::Result<DocumentOutcome> {
        let started = std::time::Instant::now();
        // BLK-8/RBLK-2: per-document recorder isolation — same page numbers
        // across documents must never accumulate into one profile.
        commit_recorder.reset();
        // M4.2/D-59/D-63: the structure engine spawns at document start —
        // BEFORE any identity write, resume classification or page product.
        // Every startup-class failure is a HARD error (no products).
        // M4.3 P2b-3: the live identity slot — the lazy engine writes the
        // verified identity here at spawn; committed pages pin it so
        // engine-era products carry the engine-era pin.
        let structure_identity_slot: std::rc::Rc<
            std::cell::RefCell<Option<ocrx_output::StructureRereadIdentity>>,
        > = std::rc::Rc::default();
        let mut structure_engine_handle = if options.structure_reread.is_some() {
            if options.structure_strict {
                Some(StructureEngineHandle::Eager(
                    crate::structure_engine::StructureEngineClient::spawn_from_env()
                        .map_err(std::io::Error::other)?,
                ))
            } else if options.resume {
                // P2b-3 BLOCK-2 fix: resume classification compares the doc
                // identity EXACTLY — resolve the engine before classifying
                // so the side carries the real identity (spawn failure
                // degrades, preserving best-effort semantics).
                match crate::structure_engine::StructureEngineClient::spawn_from_env() {
                    Ok(client) => {
                        *structure_identity_slot.borrow_mut() =
                            Some(client.structure_reread_identity());
                        Some(StructureEngineHandle::Eager(client))
                    }
                    Err(error) => {
                        // best-effort degrade (doc-level): products keep the
                        // OFF shape; the summary carries no identity.
                        eprintln!(
                            "warn: table-structure reread degraded to off (default best-effort): {error}"
                        );
                        None
                    }
                }
            } else {
                let mut lazy = crate::structure_engine::LazyStructureEngine::new();
                lazy.set_identity_slot(structure_identity_slot.clone());
                Some(StructureEngineHandle::Lazy(lazy))
            }
        } else {
            None
        };
        // M4.2 BLOCK-1: the identity of the regions file this document
        // consumes ("" when absent) — pins reread products to the exact
        // regions content and makes a mis-passed file auditable.
        // Re-review 2026-12-03 BLOCK-2: resolve through the SAME
        // `resolved_regions_path` the provider consumes — the auto-regions
        // empty-path marker previously hashed the empty path itself,
        // leaving auto-mode checkpoints with regions_sha256="".
        let input_stem_early = input
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let regions_identity = options
            .reread
            .as_ref()
            .or(options.structure_reread.as_ref())
            .map(|reread| {
                let resolved = reread.resolved_regions_path(output, &input_stem_early);
                crate::region_provider::FileRegionProvider::regions_file_identity_at(resolved)
            })
            .unwrap_or_default();
        let mut structure_identity: Option<ocrx_output::StructureRereadIdentity> =
            structure_engine_handle
                .as_ref()
                .and_then(|handle| handle.hello_identity())
                .map(|hello| ocrx_output::StructureRereadIdentity {
                    engine: hello.engine.clone(),
                    models_revision: hello.models_revision.clone(),
                    protocol_revision: hello.protocol_revision.clone(),
                    device: hello.device.clone(),
                    availability: "engine".to_owned(),
                    degraded_reason: None,
                    degraded_from_page: None,
                    paddleocr: hello.paddleocr.clone(),
                    paddlex: hello.paddlex.clone(),
                    paddlepaddle: hello.paddlepaddle.clone(),
                    models_sha256: hello
                        .models_sha256
                        .iter()
                        .map(|(name, hash)| (name.clone(), hash.sha256.clone()))
                        .collect(),
                });
        let failure =
            |code: u8, kind: &str, message: &str, cause: Option<String>| DocumentOutcome {
                input: input.to_path_buf(),
                output_dir: output.to_path_buf(),
                summary: JobSummary {
                    selected_pages: 0,
                    completed_pages: 0,
                    failed_pages: 0,
                    truncated_pages: 0,
                    degenerated_pages: 0,
                    think_blocks_stripped: 0,
                    tables_reread_total: 0,
                    replaced_total: 0,
                    structure_reread_json: String::new(),
                    warnings: Vec::new(),
                    diagnostics: Vec::new(),
                    cancelled: false,
                },
                pages: Vec::new(),
                backend: None,
                identity: None,
                markdown_path: None,
                document_type: String::new(),
                routing_counts: RoutingCounts::default(),
                pdf_routing: Vec::new(),
                images_count: 0,
                elapsed_ms: 0,
                telemetry_delta: None,
                step_profile_delta: None,
                failure: Some(DocumentFailure {
                    code,
                    kind: kind.to_owned(),
                    message: message.to_owned(),
                    cause,
                }),
            };
        // X1 protocol ③/④: the document scheduling boundary (the first
        // document included — the owner swap clears prefetch state).
        pdf.begin_document(input);
        // Step 1: page count (PDF errors surface before any model work).
        let page_count = match pdf.page_count(input) {
            Ok(count) => count,
            Err(error) => {
                return Ok(failure(
                    3,
                    "input",
                    "unable to read PDF page count",
                    Some(error.to_string()),
                ));
            }
        };
        // BLK-4: validate the RAW selection BEFORE any filtering — an
        // out-of-range selection is a usage error (exit 2), never a silent
        // empty scan.
        let pages: Vec<usize> = match &options.pages {
            Some(selection) => {
                if selection
                    .iter()
                    .any(|page| *page == 0 || *page > page_count)
                {
                    return Ok(failure(
                        2,
                        "usage",
                        "page selection is out of range",
                        Some(format!("pdf has {page_count} pages")),
                    ));
                }
                selection.clone()
            }
            None => (1..=page_count).collect(),
        };
        let required_tier = if options.quality_tier == "l1" {
            QualityTier::L1
        } else {
            QualityTier::L2
        };
        // Step 2: analysis.
        emit(ScanEvent::Analyzing {
            completed: 0,
            total: pages.len() as u32,
        });
        let classifications = pdf.analyze(input, &pages, required_tier).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("unable to analyze PDF pages: {error}"),
            )
        })?;
        if options.pdf_mode == "text"
            && classifications.iter().any(|classification| {
                !matches!(classification.page_type, PageType::Empty)
                    && ocrx_pdf::plan_page_checked(ocrx_core::PdfMode::Text, *classification)
                        .is_err()
            })
        {
            return Ok(failure(
                3,
                "pdf_native",
                "text mode requires every non-empty page to be reliable native text",
                None,
            ));
        }
        // Shared identity scaffolding: input hash + PDF-side compatibility.
        let input_sha256 = ocrx_primitives::sha256_file(input)
            .map_err(|error| std::io::Error::new(error.kind(), error.to_string()))?;
        let pdf_identity = PdfIdentity {
            pdf_mode: options.pdf_mode.clone(),
            quality_tier: options.quality_tier.clone(),
            // Upstream bumped the routing/extractor contract (main 2921/2946
            // hunk): v2 signals ride the same wire format; the version bump
            // intentionally invalidates older checkpoints so pages produced
            // under v1 routing are reprocessed.
            classifier_version: "pdf-route-v2".to_owned(),
            extractor_version: "pdf-text-v2".to_owned(),
            platform: current_platform(),
        };
        let native_compatibility = ScanCompatibility::native_or_empty(
            &input_sha256,
            ScanRoute::NativeText,
            pdf_identity.clone(),
        );
        // Step 3: resume classification (static pre-compare; zero-load path).
        // O3-T15: the prompt triplet comes from the requested model's pack.
        let request_model = ocrx_inference_api::ModelId::new(&options.model).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
        })?;
        let adapter = AdapterId::new(&options.adapter).expect("CLI-resolved adapter id is valid");
        let pack = crate::ocr::prompt::pack_for_adapter(&adapter);
        // Region-native pipeline plan D-1/D-8: the page pipeline resolves
        // against the adapter's declared capability before any page work —
        // it decides the runtime's image budget at prepare, the identity of
        // every page product, and (from P1-4) the per-page branch.
        let capability = match service.capability(&adapter) {
            Ok(capability) => capability,
            Err(error) => {
                return Ok(failure(
                    3,
                    "page_pipeline",
                    "adapter capability could not be resolved",
                    Some(error.to_string()),
                ));
            }
        };
        let page_mode = match capability.resolve_page_mode(options.page_pipeline, &adapter) {
            Ok(page_mode) => page_mode,
            Err(error) => {
                return Ok(failure(
                    2,
                    "usage",
                    "the requested page pipeline is not available for this model",
                    Some(error.to_string()),
                ));
            }
        };
        let region_native = page_mode == ocrx_inference_api::PageMode::RegionNative;
        let page_pipeline: Option<ocrx_output::PagePipelineIdentity> = if region_native {
            let Some(setup) = options.region_native.as_ref() else {
                return Ok(failure(
                    3,
                    "page_pipeline",
                    "region-native page pipeline requested without a resolved layout model",
                    Some(
                        "internal wiring bug: the CLI must resolve the layout model first"
                            .to_owned(),
                    ),
                ));
            };
            match crate::pipeline::page_pipeline_identity(
                &capability,
                &setup.identity,
                setup.merge_blocks,
                setup.official_crop,
                &setup.postprocess,
            ) {
                Ok(identity) => Some(identity),
                Err(error) => {
                    return Ok(failure(
                        3,
                        "page_pipeline",
                        "the adapter's capability profile cannot run the region-native pipeline",
                        Some(error.to_string()),
                    ));
                }
            }
        } else {
            None
        };
        let side = ScanOcrSide {
            prompt_id: pack.id.to_owned(),
            prompt_version: pack.version.to_owned(),
            prompt_schema_version: pack.schema_version,
            dpi: options.dpi,
            max_image_tokens: options.max_image_tokens,
            max_output_tokens: options.max_output_tokens,
            context_size: options.context_size,
            pixel_width_budget: 2880,
            pixel_height_budget: 2880,
            page_parser_version: "ovis-page-v1".to_owned(),
            // R2.5/BLK-5: the side mirrors the effective reread config —
            // the same mapping the stored identity uses (with_reread).
            table_reread: options.reread.is_some(),
            formula_reread: false,
            layout_model_id: options
                .reread
                .as_ref()
                .or(options.structure_reread.as_ref())
                .map(|r| r.layout_model_id.clone())
                .unwrap_or_default(),
            layout_model_assets_sha256: options
                .reread
                .as_ref()
                .or(options.structure_reread.as_ref())
                .map(|r| r.layout_assets_sha256.clone())
                .unwrap_or_default(),
            reread_prompt_version: if options.reread.is_some() {
                crate::ocr::prompt::reread::TABLE_REREAD_PROMPT_VERSION.to_owned()
            } else {
                String::new()
            },
            // M4.2/D-63 generation mapping: SLANet ON = 3; old-flag-only ON
            // = 2 (VLM era semantics; F6 disabled); all-OFF = 0.
            reread_rules_generation: if options.structure_reread.is_some() {
                crate::reread::REREAD_RULES_GENERATION
            } else if options.reread.is_some() {
                crate::reread::VLM_REREAD_RULES_GENERATION
            } else {
                0
            },
            table_structure_reread: structure_identity.clone(),
            regions_sha256: regions_identity.clone(),
            table_routing_model_id: options
                .table_routing
                .as_ref()
                .map(|setup| setup.identity.layout_model_id.clone())
                .unwrap_or_default(),
            table_routing_assets_sha256: options
                .table_routing
                .as_ref()
                .map(|setup| setup.identity.layout_assets_sha256.clone())
                .unwrap_or_default(),
            table_routing_pipeline: if options.table_routing.is_some() {
                crate::ocr::table_routing::TABLE_ROUTING_PIPELINE_VERSION.to_owned()
            } else {
                String::new()
            },
            page_pipeline: page_pipeline.clone(),
        };
        let statik: Option<StaticInferenceIdentity> = if shared_prepared.is_none() {
            service
                .static_identity(&request_model, &options.requested_profile)
                .ok()
        } else {
            // A shared session already exists: its identity is authoritative
            // for later final compares, but the static query stays the
            // pre-compare source (RBLK-4).
            service
                .static_identity(&request_model, &options.requested_profile)
                .ok()
        };
        let mut resume_reuse: Vec<u32> = Vec::new();
        let mut resume_pending: Vec<u32> = Vec::new();
        let mut resume_incomplete: Vec<V6Checkpoint> = Vec::new();
        // Reused truncated/degenerated pages keep their incomplete flags in
        // the merged document (legacy collect_verified_page_markdowns rule).
        let mut reuse_incomplete: Vec<(u32, PageIncomplete)> = Vec::new();
        // BLK-2: per-page reuse stats so a final-compare demotion can roll
        // its contribution back out of the aggregates.
        let mut reuse_stats: std::collections::HashMap<u32, (u32, bool, Vec<String>)> =
            std::collections::HashMap::new();
        let mut reuse_think: u64 = 0;
        let mut reuse_truncated: u32 = 0;
        let mut reuse_warnings: HashSet<String> = HashSet::new();
        let mut resume_markdown: Vec<PageMarkdown> = Vec::new();
        let static_context = |has_pending: bool| ResumeContext {
            input_sha256: &input_sha256,
            pdf: &pdf_identity,
            side: &side,
            statik: statik.as_ref(),
            session_identity: None,
            has_pending_decode: has_pending,
        };
        if options.resume {
            for page in &pages {
                let page_u32 = u32::try_from(*page).unwrap_or(u32::MAX);
                let path = output.join(format!("page-{page_u32:04}.checkpoint"));
                let Ok(file) = ocrx_output::read_any(&path) else {
                    continue;
                };
                let disposition = classify(&file, output, &static_context(false));
                match disposition {
                    PageDisposition::Reuse {
                        think_blocks_stripped,
                        truncated,
                        warnings,
                    } => {
                        reuse_think += u64::from(think_blocks_stripped);
                        if truncated {
                            reuse_truncated += 1;
                            reuse_incomplete.push((page_u32, PageIncomplete::Truncated));
                        }
                        reuse_warnings.extend(warnings.iter().cloned());
                        reuse_stats.insert(
                            page_u32,
                            (think_blocks_stripped, truncated, warnings.clone()),
                        );
                        // The checkpoint route decides the collection scope.
                        let is_ocr = matches!(
                            ocrx_output::read_any(&path),
                            Ok(ocrx_output::CheckpointFile::V6(checkpoint))
                                if checkpoint.compatibility.route == ScanRoute::Ocr
                        );
                        if is_ocr {
                            resume_reuse.push(page_u32);
                        } else {
                            // Native/empty pages collect through the normal
                            // verified merge below.
                        }
                    }
                    PageDisposition::PendingOcr => resume_pending.push(page_u32),
                    PageDisposition::Reprocess { .. } => {
                        if let Ok(ocrx_output::CheckpointFile::V6(checkpoint)) =
                            ocrx_output::read_any(&path)
                            && checkpoint.status == V6Status::Complete
                            && (checkpoint.truncated || checkpoint.degenerated)
                        {
                            resume_incomplete.push(checkpoint);
                        }
                    }
                }
            }
            // Pending checkpoints upgrade to the fresh v6 pending identity.
            for page in &resume_pending {
                let _ = commit_pending_ocr_v6(
                    output,
                    *page,
                    &V6Checkpoint {
                        rescued_by: None,
                        page_number: *page,
                        status: V6Status::PendingOcr,
                        compatibility: native_compatibility.clone(),
                        output_sha256: String::new(),
                        truncated: false,
                        degenerated: false,
                        attempts: 1,
                        raw: None,
                        warnings: vec!["pending-ocr".to_owned()],
                        think_blocks_stripped: 0,
                        audit: None,
                    },
                );
            }
        }
        // Initial plans (plan §6.3 step 2).
        let initial_queue = initial_queue_for_mode(&options.pdf_mode, &pages, &classifications);
        let initial_queue: Vec<OcrQueuePage> = initial_queue
            .into_iter()
            .filter(|page| {
                !resume_reuse.contains(&page.page) && !resume_pending.contains(&page.page)
            })
            .collect();
        let native_candidates: Vec<u32> = if options.pdf_mode == "ocr" {
            Vec::new()
        } else {
            native_candidate_pages(&pages, &classifications)
                .into_iter()
                .filter(|page| !resume_reuse.contains(page) && !resume_pending.contains(page))
                .collect()
        };
        // Step 4: native-first phase (auto fallback / text termination).
        let mut native_markdown: Vec<PageMarkdown> = Vec::new();
        let native_failed: Vec<(u32, String)> = Vec::new();
        // Both callbacks need `&mut pdf`; share it through a RefCell for the
        // phase's duration (the phase is strictly sequential).
        let pdf_cell = std::cell::RefCell::new(pdf);
        let native_phase = run_native_first_phase(
            &options.pdf_mode,
            &native_candidates,
            |page| {
                pdf_cell
                    .borrow_mut()
                    .extract_native(page)
                    .map_err(|error| error.to_string())
                    .and_then(|native| {
                        ocrx_pdf::validate_native_candidate(page, &native, required_tier)
                            .map(|_| ())
                            .map_err(|reason| reason.as_str().to_owned())
                    })
            },
            |page| {
                if cancellation.is_cancelled() {
                    return Ok(());
                }
                let native = pdf_cell
                    .borrow_mut()
                    .extract_native(page)
                    .map_err(|error| error.to_string())?;
                let classification = pages
                    .iter()
                    .position(|selected| *selected as u32 == page)
                    .and_then(|index| classifications.get(index).copied())
                    .ok_or_else(|| "native_classification_missing".to_owned())?;
                let (markdown, page_json) = ocrx_pdf::native_pdf_page_artifacts(
                    page,
                    &native,
                    classification,
                    required_tier,
                )
                .map_err(|reason| format!("page {page}: {}", reason.as_str()))?;
                let checkpoint = V6Checkpoint {
                    rescued_by: None,
                    page_number: page,
                    status: V6Status::Complete,
                    compatibility: native_compatibility.clone(),
                    output_sha256: String::new(),
                    truncated: false,
                    degenerated: false,
                    attempts: 1,
                    raw: None,
                    warnings: Vec::new(),
                    think_blocks_stripped: 0,
                    audit: None,
                };
                commit_native_page_v6(output, page, &markdown, &page_json, &checkpoint)
                    .map_err(|error| error.to_string())?;
                native_markdown.push(PageMarkdown {
                    page_number: page,
                    content: markdown,
                    incomplete: None,
                });
                Ok(())
            },
        );
        let native_phase = match native_phase {
            Ok(phase) => phase,
            Err(error) => {
                return Ok(failure(
                    3,
                    "pdf_native",
                    "native PDF text extraction failed",
                    Some(error),
                ));
            }
        };
        native_markdown.sort_by_key(|page| page.page_number);
        // Empty pages commit (no model work). The count feeds the summary
        // (the markdown vec moves into the merge below).
        let mut empty_markdown: Vec<PageMarkdown> = Vec::new();
        let mut empty_committed: u32 = 0;
        for (page, classification) in pages.iter().zip(&classifications) {
            if classification.page_type != PageType::Empty {
                continue;
            }
            let page_u32 = u32::try_from(*page).unwrap_or(u32::MAX);
            let (empty_markdown_line, page_json) =
                ocrx_pdf::empty_pdf_page_artifacts(page_u32, *classification)
                    .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
            let checkpoint = V6Checkpoint {
                rescued_by: None,
                page_number: page_u32,
                status: V6Status::Complete,
                compatibility: native_compatibility.clone(),
                output_sha256: String::new(),
                truncated: false,
                degenerated: false,
                attempts: 1,
                raw: None,
                warnings: Vec::new(),
                think_blocks_stripped: 0,
                audit: None,
            };
            commit_native_page_v6(
                output,
                page_u32,
                &empty_markdown_line,
                &page_json,
                &checkpoint,
            )
            .map_err(|error| std::io::Error::other(error.to_string()))?;
            empty_committed += 1;
            empty_markdown.push(PageMarkdown {
                page_number: page_u32,
                content: empty_markdown_line,
                incomplete: None,
            });
        }
        // Step 5: final OCR queue + on-demand prepare.
        let mut final_queue =
            crate::native::ocr_queue_after_native_phase(&initial_queue, &native_phase);
        final_queue.retain(|page| !resume_reuse.contains(&page.page));
        // Pending resume pages rejoin the decode queue (fresh v6 identity).
        final_queue = merge_ocr_queue(
            &final_queue,
            &resume_pending
                .iter()
                .map(|page| OcrQueuePage {
                    page: *page,
                    fallback_reason: Some("pending-ocr".to_owned()),
                })
                .collect::<Vec<_>>(),
        );
        let mut decode_pages = service_pages_from_ocr_queue(&final_queue);
        let has_pending_decode = !decode_pages.is_empty();
        // Two-phase continuation: with pending decode pages, the reused OCR
        // candidates must survive the final compare against the executing
        // identity (RBLK-6); without any, pre-compare was terminal (RBLK-8).
        let mut final_compare_failures: Vec<u32> = Vec::new();
        if has_pending_decode {
            if session.is_none() {
                // Prepare once (invocation-shared).
                let request = PrepareRequest {
                    model: ocrx_inference_api::ModelId::new(&options.model).map_err(|error| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                    })?,
                    requested_profile: options.requested_profile.clone(),
                    requested_device: options.requested_device.clone(),
                    // Whole-page: the scan-level fixed budget (unchanged).
                    // Region-native: the budget the adapter declares.
                    image_budget: crate::pipeline::runtime_image_budget(
                        &capability,
                        region_native,
                        options.max_image_tokens,
                    ),
                    context_size: options.context_size,
                    install: options.install,
                };
                let mut interaction = ocrx_inference_api::NonInteractive;
                let mut interaction = AcceptingInteraction {
                    inner: &mut interaction,
                };
                match service.prepare(request, &mut interaction) {
                    Ok(prepared) => {
                        *identity = Some(prepared.session.identity().clone());
                        *session = Some(prepared.session);
                        *shared_prepared = Some(PreparedRun {
                            warnings: prepared.warnings.clone(),
                        });
                    }
                    Err(error) => {
                        // Model preparation failure: keep recoverable pending
                        // state for the OCR pages; committed pages survive.
                        for page in &decode_pages {
                            write_pending_ocr(
                                output,
                                *page,
                                &native_compatibility,
                                "ocr_required_but_unavailable",
                            )?;
                        }
                        return Ok(failure(
                            4,
                            "model",
                            "model preparation failed",
                            Some(error.to_string()),
                        ));
                    }
                }
            }
            // Final compare against the executing session (RBLK-6).
            let executing = session.as_ref().map(|session| session.identity().clone());
            for page in &resume_reuse {
                let path = output.join(format!("page-{page:04}.checkpoint"));
                let Ok(Ok(ocrx_output::CheckpointFile::V6(checkpoint))) =
                    ocrx_output::read_any(&path).map(Ok::<_, std::io::Error>)
                else {
                    continue;
                };
                // Phase 1 re-gates on the SAME static identity the
                // pre-compare used; phase 2 is authoritative against the
                // executing session. `statik: None` here rejected every
                // candidate at the pre-compare gate — real-model resume
                // demoted and re-decoded the whole document.
                let context = ResumeContext {
                    input_sha256: &input_sha256,
                    pdf: &pdf_identity,
                    side: &side,
                    statik: statik.as_ref(),
                    session_identity: executing.as_ref(),
                    has_pending_decode: true,
                };
                if !matches!(
                    classify(
                        &ocrx_output::CheckpointFile::V6(checkpoint),
                        output,
                        &context
                    ),
                    PageDisposition::Reuse { .. }
                ) {
                    final_compare_failures.push(*page);
                }
            }
            if !final_compare_failures.is_empty() {
                // Inconsistent candidates reprocess: never a mixed document.
                // BLK-2: the demoted pages must JOIN the decode queue AND
                // leave the reuse bookkeeping, otherwise they are neither
                // decoded nor collected (silent page loss reported as
                // success).
                resume_reuse.retain(|page| !final_compare_failures.contains(page));
                final_queue = merge_ocr_queue(
                    &final_queue,
                    &final_compare_failures
                        .iter()
                        .map(|page| OcrQueuePage {
                            page: *page,
                            fallback_reason: Some("final-compare-mismatch".to_owned()),
                        })
                        .collect::<Vec<_>>(),
                );
                // BLK-2: rebuild the actual decode queue from the merged
                // queue — the old decode_pages predates the demotion.
                decode_pages = service_pages_from_ocr_queue(&final_queue);
                // BLK-2: roll back the reuse counters accumulated during
                // static classification for the demoted pages.
                for page in &final_compare_failures {
                    if let Some(stats) = reuse_stats.remove(page) {
                        reuse_think = reuse_think.saturating_sub(u64::from(stats.0));
                        if stats.1 {
                            reuse_truncated = reuse_truncated.saturating_sub(1);
                        }
                        for warning in &stats.2 {
                            reuse_warnings.remove(warning);
                        }
                    }
                }
            }
        }
        // Collect the reused OCR pages' markdown (identity-verified above).
        for page in &resume_reuse {
            let collected = collect_page_markdowns(output, &[*page]).unwrap_or_default();
            let incomplete = reuse_incomplete
                .iter()
                .find(|(page_number, _)| *page_number == *page)
                .map(|(_, incomplete)| *incomplete)
                .or_else(|| {
                    resume_incomplete
                        .iter()
                        .find(|checkpoint| checkpoint.page_number == *page)
                        .map(|checkpoint| {
                            if checkpoint.degenerated {
                                PageIncomplete::Degenerated
                            } else {
                                PageIncomplete::Truncated
                            }
                        })
                });
            for markdown in collected {
                resume_markdown.push(PageMarkdown {
                    incomplete,
                    ..markdown
                });
            }
        }
        // Step 6: windowed OCR (only when pages remain and a session exists).
        let mut ocr_summary = JobSummary {
            selected_pages: decode_pages.len().min(u32::MAX as usize) as u32,
            completed_pages: 0,
            failed_pages: 0,
            truncated_pages: 0,
            degenerated_pages: 0,
            think_blocks_stripped: 0,
            tables_reread_total: 0,
            replaced_total: 0,
            structure_reread_json: String::new(),
            warnings: Vec::new(),
            diagnostics: Vec::new(),
            cancelled: false,
        };
        if has_pending_decode {
            let executing = session.as_mut().expect("prepare succeeded above");
            let executing: &mut dyn ocrx_inference_api::InferenceSession = executing.as_mut();
            let compatibility = crate::compatibility::ocr_compatibility(
                &input_sha256,
                pdf_identity.clone(),
                executing.identity(),
                &crate::compatibility::ScanOcrConfig {
                    dpi: options.dpi,
                    max_image_tokens: options.max_image_tokens,
                    max_output_tokens: options.max_output_tokens,
                    context_size: options.context_size,
                    prompt_id: pack.id.to_owned(),
                    prompt_version: pack.version.to_owned(),
                    prompt_schema_version: pack.schema_version,
                    ..crate::compatibility::ScanOcrConfig::default()
                }
                .with_reread(options.reread.as_ref())
                .with_table_routing(options.table_routing.as_ref().map(|setup| &setup.identity))
                .with_structure_reread(
                    options.structure_reread.as_ref(),
                    structure_identity.as_ref(),
                )
                .with_regions_identity(&regions_identity)
                .with_page_pipeline(page_pipeline.as_ref()),
            );
            let config = WindowConfig {
                structure_identity_slot: Some(structure_identity_slot.clone()),
                compatibility: &compatibility,
                resume: false,
                keep_pages: options.keep_pages,
                column_split_enabled: options.column_split_retry,
                max_output_tokens: options.max_output_tokens,
                prompt: pack.prompt,
                // SP-T01: env-gated boundary instrumentation sink.
                boundary_samples_out: std::env::var_os("OCRX_BOUNDARY_SAMPLES_OUT")
                    .filter(|value| !value.is_empty())
                    .map(std::path::PathBuf::from),
                // Option-a mitigation: per-model degeneration ladder,
                // backend-restricted enablement (BLOCK-4 fix option b):
                // the CUDA face keeps the pre-spike rung set.
                ladder: crate::ladder_for_adapter_on_device(
                    &adapter,
                    executing.identity().backend.as_str(),
                ),
                // SP-T01 round-6: the effective base grid (resolved
                // per-model default), recorded in boundary samples.
                base_image_tokens: options.max_image_tokens,
            };
            let mut slot_events: Vec<(u32, u32, u64)> = Vec::new();
            // M4.2/D-64: the regions provider arms for EITHER flag (the
            // sidecar regions JSON feeds F1-F5 and F6 alike); each ENGINE
            // is constructed only when its own flag is on. The provider
            // degrades to empty (skip) on any read problem.
            //
            // M4.2 RBLK-1: provenance validation BEFORE consumption — the
            // sidecar must record the frozen layout model+revision and its
            // page set must fit this document; anything else degrades to
            // the empty provider (never consumed, never trusted).
            let input_stem = input
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            let document_page_count =
                u32::try_from(pdf_cell.borrow_mut().page_count(input).unwrap_or(0))
                    .unwrap_or(u32::MAX);
            let regions_path = options
                .reread
                .as_ref()
                .or(options.structure_reread.as_ref())
                .map(|reread| reread.resolved_regions_path(output, &input_stem))
                .unwrap_or_else(|| std::path::PathBuf::from("regions.json"));
            // M4.3 review BLOCK-2: strict route-A validation — a stale,
            // truncated, or foreign-provenance regions file is a hard error
            // under explicit `on` (startup-class, D-63 (2)) and degrades the
            // document's reread arm to empty under best-effort (default).
            let validated = crate::region_provider::FileRegionProvider::open_validated(
                &regions_path,
                &input_sha256,
                document_page_count,
            );
            let reread_provider = match validated {
                Ok(provider) => Some(provider),
                Err(provenance_error) => {
                    if options.structure_strict {
                        return Ok(failure(
                            3,
                            "regions",
                            "explicit-on regions sidecar failed provenance validation",
                            Some(format!(
                                "{provenance_error} (path: {})",
                                regions_path.display()
                            )),
                        ));
                    }
                    eprintln!(
                        "warn: regions sidecar provenance mismatch ({provenance_error}) — reread degraded to empty for {input_stem}"
                    );
                    Some(crate::region_provider::FileRegionProvider::empty())
                }
            };
            let mut reread_provider = reread_provider.map(|provider| {
                Box::new(provider) as Box<dyn crate::region_provider::RegionProvider>
            });
            // Table-routing arm: the route-B layout detector loads here
            // (one session per document); an explicit-arm load failure is a
            // startup-class error (exit 3), mirroring the strict regions
            // provenance face.
            let mut table_routing_state: Option<Box<dyn crate::ocr::table_routing::RegionSource>> =
                match options.table_routing.as_ref() {
                    Some(setup) => {
                        match ocrx_layout::detector::LayoutDetector::load(&setup.model_path) {
                            Ok(detector) => {
                                Some(Box::new(crate::ocr::table_routing::TableRoutingState {
                                    detector,
                                    conf: setup.conf,
                                })
                                    as Box<dyn crate::ocr::table_routing::RegionSource>)
                            }
                            Err(error) => {
                                return Ok(failure(
                                    3,
                                    "layout",
                                    "route-B layout model failed to load",
                                    Some(format!("{}: {error}", setup.model_path.display())),
                                ));
                            }
                        }
                    }
                    None => None,
                };
            // Region-rescue prompts: paddleocr-vl uses its frozen task
            // tags + cell-token conversion; ovisocr3 has no task tags —
            // every region rides the adapter's whole-page prompt.
            let region_prompts = if adapter.as_str() == "paddleocr-vl" {
                crate::ocr::table_routing::RegionPrompts::paddle()
            } else {
                crate::ocr::table_routing::RegionPrompts::tagless(pack.prompt)
            };
            let mut arms = crate::app::RereadArms {
                provider: reread_provider.as_mut().map(|provider| {
                    &mut **provider as &mut dyn crate::region_provider::RegionProvider
                }),
                vlm_armed: options.reread.is_some(),
                structure: structure_engine_handle
                    .as_mut()
                    .map(|engine| engine as &mut dyn crate::structure_engine::StructureTableEngine),
                table_routing: table_routing_state
                    .as_mut()
                    .map(|state| &mut **state as &mut dyn crate::ocr::table_routing::RegionSource),
                region_prompts,
            };
            let mut progress = |page: u32, event: ocrx_primitives::GenerationProgress| {
                slot_events.push((page, event.generated_tokens, event.elapsed_seconds));
            };
            // Page mode branch (plan §3): the region-native pipeline runs
            // its own page loop once the layout source is loaded — a load
            // failure is a startup-class error (exit 3), like the routing
            // arm's detector.
            match options.region_native.as_ref().filter(|_| region_native) {
                Some(setup) => {
                    let mut source = match self.load_layout_source(setup) {
                        Ok(source) => source,
                        Err(error) => {
                            return Ok(failure(
                                3,
                                "layout",
                                "region-native layout model failed to load",
                                Some(format!("{}: {error}", setup.model_path.display())),
                            ));
                        }
                    };
                    ocr_summary = crate::window::run_pages_region_native(
                        executing,
                        renderer,
                        source.as_mut(),
                        &decode_pages,
                        output,
                        &config,
                        &capability,
                        &crate::pipeline::label_policy(&setup.postprocess),
                        commit_recorder,
                        cancellation,
                        &mut progress,
                        setup.merge_blocks,
                        setup.official_crop,
                        &mut arms,
                    )?;
                }
                None => {
                    ocr_summary = run_pages_with_session(
                        executing,
                        renderer,
                        &decode_pages,
                        output,
                        &config,
                        commit_recorder,
                        cancellation,
                        &mut progress,
                        &mut arms,
                    )?;
                }
            }
            for (page, tokens, elapsed) in slot_events {
                emit(ScanEvent::PageProgress {
                    page,
                    generated_tokens: tokens,
                    elapsed_seconds: elapsed,
                });
            }
        }
        // Step 7: merge + routing sidecars.
        let mut all_markdown: Vec<PageMarkdown> = Vec::new();
        all_markdown.extend(native_markdown);
        all_markdown.extend(empty_markdown);
        all_markdown.extend(resume_markdown);
        // OCR pages collect from disk (committed by the window loop).
        let committed_ocr: Vec<u32> = decode_pages
            .iter()
            .copied()
            .filter(|page| output.join(format!("page-{page:04}.checkpoint")).is_file())
            .collect();
        let mut ocr_markdown = collect_page_markdowns(output, &committed_ocr).unwrap_or_default();
        // Reuse-flag incomplete pages from the window summary diagnostics.
        for markdown in &mut ocr_markdown {
            let diagnostic = ocr_summary
                .diagnostics
                .iter()
                .find(|entry| entry.page == markdown.page_number);
            markdown.incomplete = diagnostic.and_then(|entry| {
                if entry
                    .warnings
                    .iter()
                    .any(|warning| warning == "degenerated")
                {
                    Some(PageIncomplete::Degenerated)
                } else if entry.status == "failed" {
                    Some(PageIncomplete::Truncated)
                } else {
                    None
                }
            });
        }
        all_markdown.extend(ocr_markdown);
        all_markdown.retain(|markdown| markdown.page_number > 0);
        all_markdown.sort_by_key(|markdown| markdown.page_number);
        all_markdown.dedup_by_key(|markdown| markdown.page_number);
        if all_markdown.is_empty() {
            // Stale document.md must not survive a zero-merge run.
            let _ = std::fs::remove_file(output.join("document.md"));
        } else {
            // BLK-8/RBLK-2: the finalize span is part of the commit profile —
            // record it around the merge write, per document.
            let finalize_started = std::time::Instant::now();
            finalize_document(output, all_markdown)?;
            commit_recorder.record_finalize(
                u64::try_from(finalize_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            );
        }
        // Routing sidecars reflect the final states.
        let fallback_reasons: Vec<(u32, PdfReasonCode)> = native_phase
            .fallback_pages
            .iter()
            .filter_map(|page| {
                page.fallback_reason
                    .as_ref()
                    .map(|reason| (page.page, pdf_reason_from_str(reason)))
            })
            .collect();
        let pending_set: HashSet<u32> = final_queue.iter().map(|page| page.page).collect();
        let pdf_routing = crate::report::final_routing_diagnostics_with_pending(
            &options.pdf_mode,
            &pages,
            &classifications,
            &fallback_reasons,
            &pending_set,
            &HashSet::new(),
        );
        let routing_counts = routing_counts_for_mode(
            &options.pdf_mode,
            &pages,
            &classifications,
            &fallback_reasons,
        );
        let document_type = ocrx_pdf::summarize_document_type(&classifications)
            .as_str()
            .to_owned();
        write_routing_checkpoint_sidecars_with_states(
            output,
            &options.pdf_mode,
            &pages,
            &classifications,
            &fallback_reasons,
            &pending_set,
            &HashSet::new(),
        )?;
        // Merge the summaries.
        let mut summary = JobSummary {
            selected_pages: u32::try_from(pages.len()).unwrap_or(u32::MAX),
            completed_pages: native_phase.committed_native_pages.len() as u32
                + empty_committed
                + resume_reuse.len() as u32,
            failed_pages: u32::try_from(native_failed.len()).unwrap_or(u32::MAX),
            truncated_pages: reuse_truncated,
            degenerated_pages: 0,
            think_blocks_stripped: reuse_think,
            tables_reread_total: 0,
            replaced_total: 0,
            structure_reread_json: String::new(),
            warnings: {
                let mut warnings: Vec<String> = reuse_warnings.into_iter().collect();
                warnings.sort();
                warnings
            },
            diagnostics: Vec::new(),
            cancelled: cancellation.is_cancelled(),
        };
        summary.completed_pages += ocr_summary.completed_pages;
        summary.failed_pages += ocr_summary.failed_pages;
        summary.truncated_pages += ocr_summary.truncated_pages;
        summary.degenerated_pages += ocr_summary.degenerated_pages;
        summary.think_blocks_stripped += ocr_summary.think_blocks_stripped;
        summary.tables_reread_total += ocr_summary.tables_reread_total;
        summary.replaced_total += ocr_summary.replaced_total;
        // M4.2 BLOCK-3 / RBLK-3: UNCONDITIONAL — the outcome summary must
        // carry the current run's engine identity even when EVERY page was
        // resumed (the ocr phase never runs, so ocr_summary carries nothing).
        // Without this, a fully-resumed structure run would omit
        // table_structure_reread from result.json.
        // M4.3 P2b-2: the LAZY arm finalizes here — a doc whose engine
        // spawned carries the verified identity; unprobed/degraded docs
        // keep the OFF-shaped identity (None, conservative resume).
        if let Some(StructureEngineHandle::Lazy(lazy)) = structure_engine_handle.as_ref() {
            // P2b-3: the slot carries the verified identity iff the engine
            // spawned; unprobed/degraded docs keep the OFF-shaped identity.
            let slot_value = structure_identity_slot.borrow().clone();
            match slot_value {
                Some(identity) => structure_identity = Some(identity),
                None => {
                    if let Some(error) = lazy.spawn_error() {
                        summary.warnings.push(format!(
                            "table-structure reread degraded to off (default best-effort): {error}"
                        ));
                    }
                }
            }
        }
        // M4.3 review BLOCK-1: runtime worker death must surface on the
        // summary/result with its D-71 degraded{reason, from_page} boundary —
        // not just on the per-page checkpoint identities.
        if let Some(StructureEngineHandle::Lazy(lazy)) = structure_engine_handle.as_ref()
            && let Some((from_page, reason)) = lazy.runtime_degraded()
        {
            summary.warnings.push(format!(
                "table-structure reread degraded to off from page {from_page} ({reason})"
            ));
            structure_identity = Some(ocrx_output::StructureRereadIdentity::degraded(
                structure_identity.as_ref(),
                reason,
                from_page,
            ));
        } else if options.structure_strict
            && let Some(StructureEngineHandle::Eager(eager)) = structure_engine_handle.as_ref()
            && eager.is_dead()
        {
            // Explicit-on runtime death: the scan continues (per-region
            // engine_down keep-original), but the outcome identity must show
            // the degraded boundary instead of a healthy engine era. The
            // boundary page comes from the client's own death record
            // (re-review 2026-12-03: never a hardcoded 1).
            let from_page = eager.runtime_death_page().unwrap_or(1);
            structure_identity = Some(ocrx_output::StructureRereadIdentity::degraded(
                structure_identity.as_ref(),
                "engine_down",
                from_page,
            ));
            summary.warnings.push(format!(
                "table-structure reread degraded to off from page {from_page} (engine_down)"
            ));
        }
        summary.structure_reread_json = structure_identity
            .as_ref()
            .map(|identity| serde_json::to_string(identity).unwrap_or_default())
            .unwrap_or_default();
        summary.warnings.extend(ocr_summary.warnings.clone());
        summary.diagnostics.clone_from(&ocr_summary.diagnostics);
        summary.cancelled |= ocr_summary.cancelled;
        // T1/BLK-9: per-document delta ONLY when THIS document actually used
        // the shared session to decode (has_pending_decode). A fully-reused
        // later document reports None identity/telemetry — matching its own
        // single run (RBLK-8: orchestration == individual runs). The
        // baseline still advances to the current snapshot so the NEXT
        // decoding document deltas against the right point.
        let used_session = has_pending_decode;
        let (telemetry_delta, step_profile_delta) = match (session.as_ref(), used_session) {
            (Some(executing), true) => {
                let telemetry_now = executing.telemetry();
                let step_now = executing.step_profile();
                let telemetry_delta = telemetry_now.delta_from(telemetry_base);
                let step_profile_delta =
                    step_now.map(|profile| profile.delta_from(step_profile_base));
                *telemetry_base = telemetry_now;
                if let Some(profile) = step_now {
                    *step_profile_base = profile;
                }
                (Some(telemetry_delta), step_profile_delta)
            }
            _ => (None, None),
        };
        // BLK-8/RBLK-2: T1 debug channel — both JSON files per document, only
        // on a successful non-cancelled run (cancel/failure zero writes;
        // disabled recorder = no commit profile file, disabled step channel =
        // no step profile file — the backend reports None). Write failures
        // degrade to a warning line: the debug channel never aborts a scan.
        if !cancellation.is_cancelled() && !summary.cancelled && summary.failed_pages == 0 {
            if let Some(delta) = step_profile_delta
                && let Err(error) = ocrx_output::atomic_write(
                    output.join("step-profile.json"),
                    delta.to_json().as_bytes(),
                )
            {
                eprintln!("warning: step-profile.json write failed: {error}");
            }
            if commit_recorder.enabled() {
                if let Err(error) = ocrx_output::atomic_write(
                    output.join("commit-profile.json"),
                    commit_recorder.snapshot().to_json().as_bytes(),
                ) {
                    eprintln!("warning: commit-profile.json write failed: {error}");
                }
            }
        }
        let _ = PageStatus::Pending;
        let _ = PageDiagnostic {
            page: 0,
            status: String::new(),
            stage: String::new(),
            error_code: None,
            message: None,
            audit: None,
            warnings: Vec::new(),
        };
        let markdown_path = output
            .join("document.md")
            .is_file()
            .then(|| output.join("document.md"));
        let images_count = std::fs::read_dir(output.join("images"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry.path().is_file()
                            && entry
                                .path()
                                .extension()
                                .is_some_and(|extension| extension == "png")
                            && entry.file_name().to_string_lossy().starts_with("page-")
                            && entry.file_name().to_string_lossy().contains("-figure-")
                    })
                    .count()
            })
            .unwrap_or(0);
        // BLK-9: the document reports the platform identity ONLY when it
        // actually used the shared session to decode. A fully-reused later
        // document matches its own single run (model object null).
        let document_identity = if used_session { identity.clone() } else { None };
        Ok(DocumentOutcome {
            input: input.to_path_buf(),
            output_dir: output.to_path_buf(),
            summary,
            pages: pages
                .iter()
                .map(|page| u32::try_from(*page).unwrap_or(0))
                .collect(),
            backend: document_identity
                .as_ref()
                .map(|identity| identity.backend.to_string()),
            identity: document_identity,
            telemetry_delta,
            step_profile_delta,
            markdown_path,
            document_type,
            routing_counts,
            pdf_routing,
            images_count,
            elapsed_ms: started.elapsed().as_millis(),
            failure: None,
        })
    }
}

/// Marker that this invocation already prepared a shared session.
#[derive(Debug, Clone, Default)]
pub struct PreparedRun {
    pub warnings: Vec<String>,
}

/// Install-interaction shim: the scan app runs non-interactive by default
/// (the CLI gates downloads before invoking the scan).
struct AcceptingInteraction<'a> {
    inner: &'a mut dyn ocrx_inference_api::InstallInteraction,
}

impl ocrx_inference_api::InstallInteraction for AcceptingInteraction<'_> {
    fn confirm_download(
        &mut self,
        proposals: &[ocrx_inference_api::DownloadProposal],
    ) -> Result<bool, ocrx_inference_api::InferenceError> {
        self.inner.confirm_download(proposals)
    }
}

/// Builds the initial OCR queue for a mode (port of the legacy helpers:
/// empty pages never enter, ocr-mode takes every non-empty page, auto takes
/// OCR-recommended pages).
#[must_use]
pub fn initial_queue_for_mode(
    mode: &str,
    pages: &[usize],
    classifications: &[PageClassification],
) -> Vec<OcrQueuePage> {
    let mut queue: Vec<_> = pages
        .iter()
        .zip(classifications)
        .filter_map(|(page, classification)| {
            let needs_ocr = !matches!(classification.page_type, PageType::Empty)
                && (mode == "ocr" || classification.recommended_method == ProcessingMethod::Ocr);
            needs_ocr.then_some(OcrQueuePage {
                page: u32::try_from(*page).unwrap_or(u32::MAX),
                fallback_reason: None,
            })
        })
        .collect();
    queue.sort_by_key(|page| page.page);
    queue.dedup_by_key(|page| page.page);
    queue
}

/// Initial OCR queue per mode (plan §6.3 step 2): empty pages never enter;
/// ocr-mode takes every non-empty page; auto takes OCR-recommended pages.
#[must_use]
pub fn initial_ocr_queue_for_mode(
    mode: &str,
    pages: &[usize],
    classifications: &[PageClassification],
) -> Vec<crate::state::OcrQueuePage> {
    let mut queue: Vec<_> = pages
        .iter()
        .zip(classifications)
        .filter_map(|(page, classification)| {
            let needs_ocr = !matches!(classification.page_type, PageType::Empty)
                && (mode == "ocr" || classification.recommended_method == ProcessingMethod::Ocr);
            needs_ocr.then_some(crate::state::OcrQueuePage {
                page: u32::try_from(*page).unwrap_or(u32::MAX),
                fallback_reason: None,
            })
        })
        .collect();
    queue.sort_by_key(|page| page.page);
    queue.dedup_by_key(|page| page.page);
    queue
}

/// Native candidate pages (recommended native text), sorted and deduped.
#[must_use]
pub fn native_candidate_pages(pages: &[usize], classifications: &[PageClassification]) -> Vec<u32> {
    let mut candidates: Vec<_> = pages
        .iter()
        .zip(classifications)
        .filter_map(|(page, classification)| {
            (classification.recommended_method == ProcessingMethod::NativeText)
                .then_some(u32::try_from(*page).unwrap_or(u32::MAX))
        })
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

/// Legacy reason strings back to the structured code (routing sidecars).
#[must_use]
pub fn pdf_reason_from_str(value: &str) -> PdfReasonCode {
    match value {
        "native_text_reliable" => PdfReasonCode::NativeTextReliable,
        "no_visible_content" => PdfReasonCode::NoVisibleContent,
        "image_coverage_high" => PdfReasonCode::ImageCoverageHigh,
        "mixed_content" => PdfReasonCode::MixedContent,
        "text_coverage_low" => PdfReasonCode::TextCoverageLow,
        "unicode_validity_low" => PdfReasonCode::UnicodeValidityLow,
        "duplicate_text" => PdfReasonCode::DuplicateText,
        "geometry_anomaly" => PdfReasonCode::GeometryAnomaly,
        "native_structure_unresolved" => PdfReasonCode::NativeStructureUnresolved,
        _ => PdfReasonCode::NativeValidationFailed,
    }
}

/// An all-zero signals fixture (fakes only).
#[must_use]
pub fn empty_signals() -> ocrx_pdf::PageSignals {
    ocrx_pdf::PageSignals {
        page_width: 0.0,
        page_height: 0.0,
        image_objects: 0,
        non_text_objects: 0,
        text_bbox_coverage: 0.0,
        visible_characters: 0,
        unicode_validity: 0.0,
        alphanumeric_ratio: 0.0,
        text_coverage: 0.0,
        image_coverage: 0.0,
        duplicate_text: false,
        geometry_anomaly: false,
    }
}

/// A native page passing the frozen validation thresholds (L2 tier:
/// non-empty blocks, unicode >= 0.90, alphanumeric >= 0.70, no
/// duplicates/anomalies).
pub(crate) fn valid_native_page(page: u32) -> NativePage {
    let _ = page; // the page number rides the artifacts call, not the page
    NativePage {
        text: "native body text".to_owned(),
        blocks: vec![ocrx_pdf::NativeTextBlock {
            text: "native body text".to_owned(),
            bbox: ocrx_core::NormalizedBbox {
                left: 10,
                top: 10,
                right: 400,
                bottom: 60,
            },
            order: 1,
            source: ocrx_core::BlockSource::PdfText,
        }],
        signals: ocrx_pdf::PageSignals {
            page_width: 612.0,
            page_height: 792.0,
            image_objects: 0,
            non_text_objects: 0,
            text_bbox_coverage: 0.30,
            visible_characters: 14,
            unicode_validity: 1.0,
            alphanumeric_ratio: 0.95,
            text_coverage: 0.30,
            image_coverage: 0.0,
            duplicate_text: false,
            geometry_anomaly: false,
        },
    }
}

/// Frozen routing counters (plan §6.3/legacy routing_counts_for_mode): the
/// ocr mode counts every non-empty page as OCR; auto/text count by
/// recommendation with fallback pages double-counting ocr+fallback.
#[must_use]
pub fn routing_counts_for_mode(
    mode: &str,
    pages: &[usize],
    classifications: &[PageClassification],
    fallback_reasons: &[(u32, PdfReasonCode)],
) -> RoutingCounts {
    if mode == "ocr" {
        let empty = classifications
            .iter()
            .filter(|classification| classification.recommended_method == ProcessingMethod::Empty)
            .count();
        return RoutingCounts {
            native_text: 0,
            ocr: u32::try_from(pages.len().saturating_sub(empty)).unwrap_or(u32::MAX),
            empty: u32::try_from(empty).unwrap_or(u32::MAX),
            fallback: 0,
        };
    }
    let mut counts = RoutingCounts::default();
    for (page, classification) in pages.iter().zip(classifications) {
        if fallback_reasons
            .iter()
            .any(|(number, _)| *number == *page as u32)
        {
            counts.ocr += 1;
            counts.fallback += 1;
        } else {
            match classification.recommended_method {
                ProcessingMethod::NativeText => counts.native_text += 1,
                ProcessingMethod::Ocr => counts.ocr += 1,
                ProcessingMethod::Empty => counts.empty += 1,
            }
        }
    }
    counts
}

/// Platform identifier for the compatibility identity (frozen strings).
#[must_use]
pub fn current_platform() -> String {
    if cfg!(target_os = "macos") {
        "macos".to_owned()
    } else if cfg!(target_os = "windows") {
        "windows".to_owned()
    } else {
        "unknown".to_owned()
    }
}

/// Silence the unused-planned helper import until T067 wires telemetry.
#[allow(dead_code)]
fn _planned_used() -> bool {
    planned_ocr_pages("auto", &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::identity;
    use ocrx_inference_api::CapabilityProfile;
    use std::cell::RefCell;
    use std::rc::Rc;

    use ocrx_output::commit_profile::CommitRecorder;

    /// Fake PDF: a 3-page doc, page 1 native-clean, page 2 native-invalid
    /// (falls back), page 3 empty.
    struct FakePdf {
        native_fails: Vec<u32>,
        extract_calls: RefCell<Vec<u32>>,
    }

    impl FakePdf {
        fn new() -> Self {
            Self {
                native_fails: vec![2],
                extract_calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl PdfDocumentAccess for FakePdf {
        fn page_count(&mut self, _input: &Path) -> std::io::Result<usize> {
            Ok(3)
        }

        fn analyze(
            &mut self,
            _input: &Path,
            pages: &[usize],
            _tier: QualityTier,
        ) -> std::io::Result<Vec<PageClassification>> {
            Ok(pages
                .iter()
                .map(|page| {
                    if *page == 3 {
                        PageClassification {
                            page_type: PageType::Empty,
                            confidence: ocrx_core::RouteConfidence::High,
                            recommended_method: ProcessingMethod::Empty,
                            reason: PdfReasonCode::NoVisibleContent,
                        }
                    } else {
                        PageClassification {
                            page_type: PageType::Text,
                            confidence: ocrx_core::RouteConfidence::High,
                            recommended_method: ProcessingMethod::NativeText,
                            reason: PdfReasonCode::NativeTextReliable,
                        }
                    }
                })
                .collect())
        }

        fn extract_native(&mut self, page: u32) -> std::io::Result<NativePage> {
            self.extract_calls.borrow_mut().push(page);
            if self.native_fails.contains(&page) {
                return Err(std::io::Error::other("low unicode validity"));
            }
            Ok(valid_native_page(page))
        }
    }

    /// Fake renderer (1x1 pages).
    struct FakeRenderer;

    impl PageRenderer for FakeRenderer {
        fn preflight(&mut self) -> std::io::Result<()> {
            Ok(())
        }

        fn render(&mut self, _page: u32) -> std::io::Result<crate::state::RenderedPage> {
            crate::state::RenderedPage::new(1, 1, vec![0; 3])
        }
    }

    /// Fake service: static identity resolves; prepare returns the shared
    /// fake session (counts prepares).
    struct FakeService {
        prepares: Rc<RefCell<usize>>,
        session: crate::window_tests::FakeSession,
        /// BLK-2 knob: static identity override (differs from the session's
        /// identity to force a final-compare mismatch).
        static_override: Option<StaticInferenceIdentity>,
        /// Region-native pipeline knob: the capability profile `capability()`
        /// reports (`None` = the whole-page default profile).
        capability: Option<ocrx_inference_api::CapabilityProfile>,
    }

    impl InferenceService for FakeService {
        fn prepare(
            &mut self,
            _request: PrepareRequest,
            _interaction: &mut dyn ocrx_inference_api::InstallInteraction,
        ) -> Result<ocrx_inference_api::PreparedInference, ocrx_inference_api::InferenceError>
        {
            *self.prepares.borrow_mut() += 1;
            Ok(ocrx_inference_api::PreparedInference {
                session: Box::new(self.session.clone()),
                requested_backend: ocrx_inference_api::BackendId::new("cpu").unwrap(),
                warnings: Vec::new(),
            })
        }

        fn decode_generation(&self) -> u32 {
            2
        }

        fn capability(
            &self,
            _adapter: &AdapterId,
        ) -> Result<CapabilityProfile, ocrx_inference_api::InferenceError> {
            Ok(self.capability.clone().unwrap_or_default())
        }

        fn static_identity(
            &self,
            _model: &ocrx_inference_api::ModelId,
            _requested_profile: &str,
        ) -> Result<StaticInferenceIdentity, ocrx_inference_api::InferenceError> {
            Ok(self
                .static_override
                .clone()
                .unwrap_or_else(|| StaticInferenceIdentity::from_execution(&identity())))
        }
    }

    fn options() -> DocumentOptions {
        DocumentOptions::default()
    }

    #[test]
    fn native_only_scan_never_prepares_and_writes_document() {
        let root = std::env::temp_dir().join(format!("ocrx-app-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        // All 3 pages native-clean: page 3 empty (empty commit), 1-2 native.
        let mut pdf = FakePdf::new();
        pdf.native_fails.clear();
        let prepares = Rc::new(RefCell::new(0_usize));
        let session = crate::window_tests::FakeSession::with_depth(1);
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options(),
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(outcome.documents.len(), 1);
        let document = &outcome.documents[0];
        assert!(document.failure.is_none());
        // Zero prepare: native+empty scans never touch the model (T057).
        assert_eq!(*prepares.borrow(), 0);
        assert!(document.backend.is_none());
        assert_eq!(document.summary.completed_pages, 3);
        assert_eq!(document.summary.failed_pages, 0);
        // document.md merged (3 pages) + native page artifacts exist.
        assert!(output.join("document.md").is_file());
        assert!(output.join("page-0001.md").is_file());
        assert!(output.join("page-0003.md").is_file());
        // Routing sidecars written for every page (T066).
        assert!(output.join("page-0001.routing.json").is_file());
        // No full-page PNG for native pages (no synthetic raster, T048).
        assert!(!output.join("images/page-0001.png").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn auto_fallback_prepares_once_and_decodes_the_fallback_queue() {
        let root = std::env::temp_dir().join(format!("ocrx-app-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        // Page 2 native validation fails -> OCR fallback; decode succeeds.
        let mut pdf = FakePdf::new();
        let prepares = Rc::new(RefCell::new(0_usize));
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            2,
            crate::window_tests::Program {
                text: "ocr body for page 2".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options(),
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let document = &outcome.documents[0];
        assert!(document.failure.is_none(), "{:?}", document.failure);
        // Exactly one prepare for the fallback queue (T057).
        assert_eq!(*prepares.borrow(), 1);
        // 3 committed: 1 native + 1 empty + 1 OCR.
        assert_eq!(document.summary.completed_pages, 3);
        // The OCR page wrote its artifacts (markdown + checkpoint + routing).
        assert!(output.join("page-0002.md").is_file());
        assert!(output.join("page-0002.checkpoint").is_file());
        // BLK-5: default (no --keep-pages) removes the full-page PNG;
        // figure crops under images/ stay.
        assert!(!output.join("images/page-0002.png").is_file());
        // document.md carries all three pages in order.
        let document_md = std::fs::read_to_string(output.join("document.md")).unwrap();
        assert!(document_md.contains("ocr body for page 2"));
        // The identity surfaced for the result report.
        let document_identity = document.identity.as_ref().expect("prepared identity");
        assert_eq!(document_identity.backend.as_str(), "cpu");
        assert_eq!(document.backend.as_deref(), Some("cpu"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn multi_input_shares_one_session_across_documents() {
        let root = std::env::temp_dir().join(format!("ocrx-app-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input_a = root.join("a.pdf");
        let input_b = root.join("b.pdf");
        std::fs::write(&input_a, b"a").unwrap();
        std::fs::write(&input_b, b"b").unwrap();
        let output_root = root.join("outs");
        // Both documents need OCR (ocr mode): page 1 per document.
        let pdf = FakeMultiPdf;
        let prepares = Rc::new(RefCell::new(0_usize));
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "doc a body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "doc b body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                &[input_a, input_b],
                &|input| {
                    let stem = input.file_stem().unwrap().to_string_lossy().into_owned();
                    output_root.join(stem)
                },
                &options,
                &mut { pdf },
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(outcome.documents.len(), 2);
        // X1 ModelSlot::Shared: exactly one prepare across both documents.
        assert_eq!(*prepares.borrow(), 1);
        // Both documents decoded their page 1 with the shared session.
        assert!(output_root.join("a/document.md").is_file());
        assert!(output_root.join("b/document.md").is_file());
        let a_md = std::fs::read_to_string(output_root.join("a/document.md")).unwrap();
        let b_md = std::fs::read_to_string(output_root.join("b/document.md")).unwrap();
        assert!(a_md.contains("doc a body"));
        assert!(b_md.contains("doc b body"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Session-side identity with a DIFFERENT batch depth than
    /// [`crate::test_support::identity`] (forces a final-compare mismatch).
    fn session_identity() -> ocrx_inference_api::InferenceIdentity {
        let mut id = crate::test_support::identity();
        id.batch_depth = 16;
        id
    }

    fn static_identity_for_session() -> StaticInferenceIdentity {
        StaticInferenceIdentity::from_execution(&session_identity())
    }

    /// A two-page OCR-mode doc fixture (both pages route to OCR).
    struct TwoPageOcrPdf;

    impl PdfDocumentAccess for TwoPageOcrPdf {
        fn page_count(&mut self, _input: &Path) -> std::io::Result<usize> {
            Ok(2)
        }

        fn analyze(
            &mut self,
            _input: &Path,
            pages: &[usize],
            _tier: QualityTier,
        ) -> std::io::Result<Vec<PageClassification>> {
            Ok(pages
                .iter()
                .map(|_page| PageClassification {
                    page_type: PageType::Image,
                    confidence: ocrx_core::RouteConfidence::High,
                    recommended_method: ProcessingMethod::Ocr,
                    reason: PdfReasonCode::ImageCoverageHigh,
                })
                .collect())
        }

        fn extract_native(&mut self, _page: u32) -> std::io::Result<ocrx_pdf::NativePage> {
            Ok(NativePage {
                text: String::new(),
                blocks: Vec::new(),
                signals: empty_signals(),
            })
        }
    }

    /// A two-page OCR-mode doc fixture (both pages route to OCR).
    struct FakeMultiPdf;

    impl PdfDocumentAccess for FakeMultiPdf {
        fn page_count(&mut self, _input: &Path) -> std::io::Result<usize> {
            Ok(1)
        }

        fn analyze(
            &mut self,
            _input: &Path,
            pages: &[usize],
            _tier: QualityTier,
        ) -> std::io::Result<Vec<PageClassification>> {
            Ok(pages
                .iter()
                .map(|_page| PageClassification {
                    page_type: PageType::Image,
                    confidence: ocrx_core::RouteConfidence::High,
                    recommended_method: ProcessingMethod::Ocr,
                    reason: PdfReasonCode::ImageCoverageHigh,
                })
                .collect())
        }

        fn extract_native(&mut self, _page: u32) -> std::io::Result<NativePage> {
            Ok(NativePage {
                text: String::new(),
                blocks: Vec::new(),
                signals: empty_signals(),
            })
        }
    }

    /// A service whose static identity resolves but whose prepare always
    /// fails (model unavailable) — the T068 fixture.
    struct FailingPrepareService {
        session: crate::window_tests::FakeSession,
    }

    impl InferenceService for FailingPrepareService {
        fn prepare(
            &mut self,
            _request: PrepareRequest,
            _interaction: &mut dyn ocrx_inference_api::InstallInteraction,
        ) -> Result<ocrx_inference_api::PreparedInference, ocrx_inference_api::InferenceError>
        {
            Err(ocrx_inference_api::InferenceError::RuntimeInitialization(
                "model load failed".into(),
            ))
        }

        fn decode_generation(&self) -> u32 {
            2
        }

        fn capability(
            &self,
            _adapter: &AdapterId,
        ) -> Result<CapabilityProfile, ocrx_inference_api::InferenceError> {
            Ok(CapabilityProfile::default())
        }

        fn static_identity(
            &self,
            _model: &ocrx_inference_api::ModelId,
            _requested_profile: &str,
        ) -> Result<StaticInferenceIdentity, ocrx_inference_api::InferenceError> {
            Ok(StaticInferenceIdentity::from_execution(&identity()))
        }
    }

    #[test]
    fn prepare_failure_keeps_recoverable_pending_and_committed_pages() {
        let root = std::env::temp_dir().join(format!("ocrx-app-t068-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        // auto mode: page 2 native validation fails -> OCR fallback; prepare
        // then fails (model unavailable). Page 1 (native) and page 3 (empty)
        // must survive committed; page 2 keeps recoverable pending state.
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        let mut service = FailingPrepareService { session };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options(),
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let document = &outcome.documents[0];
        let failure = document.failure.as_ref().expect("prepare failure surfaces");
        assert_eq!(failure.code, 4);
        assert_eq!(failure.kind, "model");
        // Committed native/empty pages survive.
        assert!(output.join("page-0001.md").is_file());
        assert!(output.join("page-0003.md").is_file());
        // Page 2 keeps a recoverable pending checkpoint (resume handoff).
        let pending_path = output.join("page-0002.checkpoint");
        assert!(pending_path.is_file());
        let file = ocrx_output::read_any(&pending_path).unwrap();
        match file {
            ocrx_output::CheckpointFile::V6(checkpoint) => {
                assert_eq!(checkpoint.status, ocrx_output::V6Status::PendingOcr);
                assert!(
                    checkpoint
                        .warnings
                        .iter()
                        .any(|warning| warning == "ocr_required_but_unavailable")
                );
            }
            other => panic!("expected v6 pending, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A capability profile that can run region-native (one in-prompt text
    /// task, the projector range, batch depth 4).
    fn region_capable_profile() -> CapabilityProfile {
        CapabilityProfile {
            region_tasks: vec![ocrx_inference_api::RegionTaskSpec {
                kind: ocrx_inference_api::RegionKind::Text,
                prompt: "<|begin_of_sentence|>User: <__media__>OCR:\nAssistant:\n".to_owned(),
                max_output_tokens: 64,
            }],
            image_budget: Some(ocrx_inference_api::ImageBudget::Range {
                min_tokens: 144,
                max_tokens: 1280,
            }),
            region_batch_depth: 4,
            ..CapabilityProfile::default()
        }
    }

    #[test]
    fn default_page_pipeline_writes_whole_page_products_without_the_pipeline_field() {
        // D-8/G4: `auto` on an adapter that declares region tasks but
        // defaults to whole-page decodes exactly as before — the page
        // checkpoint carries no page_pipeline field and the runtime loads
        // with the scan-level fixed budget.
        let root = std::env::temp_dir().join(format!("ocrx-app-rn-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            2,
            crate::window_tests::Program {
                text: "ocr body for page 2".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let mut service = FakeService {
            prepares: Rc::new(RefCell::new(0_usize)),
            session,
            static_override: None,
            capability: Some(region_capable_profile()),
        };
        let mut renderer = FakeRenderer;
        let outcome = ScanApplication::new()
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &DocumentOptions {
                    page_pipeline: ocrx_inference_api::PagePipelineSelector::Auto,
                    ..options()
                },
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let document = &outcome.documents[0];
        assert!(document.failure.is_none(), "{:?}", document.failure);
        assert_eq!(document.summary.completed_pages, 3);
        // The whole-page product omits the field (the compatibility is
        // stored hex-encoded, so read the checkpoint back).
        let committed = read_v6(&output, 2);
        let identity = committed.compatibility.ocr.expect("an OCR page");
        assert!(identity.page_pipeline.is_none(), "{identity:?}");
        assert!(!output.join("page-0002.region-audit.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn region_native_on_an_adapter_without_region_tasks_is_a_usage_failure() {
        let root = std::env::temp_dir().join(format!("ocrx-app-rn-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        let mut service = FakeService {
            prepares: Rc::new(RefCell::new(0_usize)),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let outcome = ScanApplication::new()
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &DocumentOptions {
                    page_pipeline: ocrx_inference_api::PagePipelineSelector::RegionNative,
                    ..options()
                },
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let failure = outcome.documents[0]
            .failure
            .as_ref()
            .expect("usage failure surfaces");
        assert_eq!(failure.code, 2);
        assert_eq!(failure.kind, "usage");
        assert!(
            failure
                .cause
                .as_deref()
                .unwrap_or_default()
                .contains("region-native"),
            "{failure:?}"
        );
        // Nothing was decoded and no page product was written.
        assert!(!output.join("page-0001.md").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn region_native_without_a_resolved_layout_model_is_a_startup_failure() {
        let root = std::env::temp_dir().join(format!("ocrx-app-rn-wiring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        let mut service = FakeService {
            prepares: Rc::new(RefCell::new(0_usize)),
            session,
            static_override: None,
            capability: Some(region_capable_profile()),
        };
        let mut renderer = FakeRenderer;
        let outcome = ScanApplication::new()
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &DocumentOptions {
                    page_pipeline: ocrx_inference_api::PagePipelineSelector::RegionNative,
                    region_native: None,
                    ..options()
                },
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let failure = outcome.documents[0]
            .failure
            .as_ref()
            .expect("startup failure surfaces");
        assert_eq!(failure.code, 3);
        assert_eq!(failure.kind, "page_pipeline");
        assert!(
            failure.message.contains("without a resolved layout model"),
            "{failure:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn region_native_with_an_unloadable_layout_model_is_a_startup_failure() {
        // The production factory loads the pinned ONNX detector: a missing
        // model fails the document before any page work (exit 3, `layout`),
        // like the routing arm's detector.
        let root = std::env::temp_dir().join(format!("ocrx-app-rn-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        let mut service = FakeService {
            prepares: Rc::new(RefCell::new(0_usize)),
            session,
            static_override: None,
            capability: Some(region_capable_profile()),
        };
        let mut renderer = FakeRenderer;
        let outcome = ScanApplication::new()
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &DocumentOptions {
                    page_pipeline: ocrx_inference_api::PagePipelineSelector::RegionNative,
                    region_native: Some(region_native_setup()),
                    ..options()
                },
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let failure = outcome.documents[0]
            .failure
            .as_ref()
            .expect("the load failure surfaces");
        assert_eq!(failure.code, 3);
        assert_eq!(failure.kind, "layout");
        assert!(
            failure.message.contains("layout model failed to load"),
            "{failure:?}"
        );
        assert!(!output.join("page-0002.md").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A resolved region-native setup pointing at a (nonexistent) model.
    fn region_native_setup() -> RegionNativeSetup {
        RegionNativeSetup {
            merge_blocks: false,
            official_crop: true,
            identity: crate::compatibility::RereadOptions {
                layout_model_id: "PP-DocLayoutV4_onnx".to_owned(),
                layout_assets_sha256: "abc".to_owned(),
                regions_path: std::path::PathBuf::new(),
            },
            model_path: std::path::PathBuf::from("layout.onnx"),
            postprocess: ocrx_models::layout::LayoutPostProcess::default(),
        }
    }

    /// Reads a page's committed v6 checkpoint (the file stores the
    /// compatibility hex-encoded, so string probes cannot see its fields).
    fn read_v6(output: &Path, page: u32) -> ocrx_output::V6Checkpoint {
        let file = ocrx_output::read_any(output.join(format!("page-{page:04}.checkpoint")))
            .expect("v6 checkpoint committed");
        let ocrx_output::CheckpointFile::V6(checkpoint) = file else {
            panic!("expected a v6 checkpoint");
        };
        checkpoint
    }

    /// A structure stage that finds one text region on every page.
    struct OneTextRegionSource;

    impl crate::pipeline::LayoutSource for OneTextRegionSource {
        fn detect_regions(
            &mut self,
            _width: u32,
            _height: u32,
            _rgb8: &[u8],
        ) -> std::io::Result<Vec<ocrx_layout::postprocess::Region>> {
            Ok(vec![ocrx_layout::postprocess::Region {
                candidate: 0,
                class_id: 22,
                score: 0.9,
                quad: [[2.0, 2.0], [30.0, 2.0], [30.0, 20.0], [2.0, 20.0]],
                rank: 0,
            }])
        }
    }

    /// The test layout factory: hands over the setup it was given and the
    /// scripted structure stage.
    struct ScriptedLayoutFactory {
        loads: Rc<RefCell<usize>>,
    }

    impl crate::pipeline::LayoutSourceFactory for ScriptedLayoutFactory {
        fn load(
            &mut self,
            model_path: &Path,
            postprocess: &ocrx_models::layout::LayoutPostProcess,
        ) -> Result<Box<dyn crate::pipeline::LayoutSource>, String> {
            *self.loads.borrow_mut() += 1;
            assert_eq!(model_path, Path::new("layout.onnx"));
            assert_eq!(
                *postprocess,
                ocrx_models::layout::LayoutPostProcess::default()
            );
            Ok(Box::new(OneTextRegionSource))
        }
    }

    /// Renders 32×32 pages (a 1×1 page has no room for a crop).
    struct BigFakeRenderer;

    impl PageRenderer for BigFakeRenderer {
        fn preflight(&mut self) -> std::io::Result<()> {
            Ok(())
        }

        fn render(&mut self, _page: u32) -> std::io::Result<crate::state::RenderedPage> {
            crate::state::RenderedPage::new(32, 32, vec![9; 32 * 32 * 3])
        }
    }

    #[test]
    fn region_native_pages_decode_through_the_region_loop() {
        // End to end through the application: page 2 (the OCR queue's only
        // page) renders, gets its structure from the loaded layout source,
        // decodes its region under the adapter's task prompt and commits a
        // page product with the region audit and the pipeline identity.
        let root = std::env::temp_dir().join(format!("ocrx-app-rn-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes").unwrap();
        let output = root.join("out");
        let mut pdf = FakePdf::new();
        let session = crate::window_tests::FakeSession::with_depth(1);
        // Region requests carry `page-2-r0`; the fake keys its programs by
        // the page number, which is the leading segment of the image id.
        session.core.push(
            2,
            crate::window_tests::Program {
                text: "region body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: Some(region_capable_profile()),
        };
        let loads = Rc::new(RefCell::new(0_usize));
        let mut renderer = BigFakeRenderer;
        let outcome = ScanApplication::with_layout_factory(Box::new(ScriptedLayoutFactory {
            loads: Rc::clone(&loads),
        }))
        .run(
            std::slice::from_ref(&input),
            &|_| output.clone(),
            &DocumentOptions {
                page_pipeline: ocrx_inference_api::PagePipelineSelector::RegionNative,
                region_native: Some(region_native_setup()),
                ..options()
            },
            &mut pdf,
            &mut renderer,
            &mut service,
            &CommitRecorder::disabled(),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .unwrap();
        let document = &outcome.documents[0];
        assert!(document.failure.is_none(), "{:?}", document.failure);
        assert_eq!(*loads.borrow(), 1, "one layout source per document");
        assert_eq!(*prepares.borrow(), 1);
        // Native page 1, OCR page 2, empty page 3.
        assert_eq!(document.summary.completed_pages, 3);
        assert_eq!(document.summary.failed_pages, 0);
        assert!(
            document.summary.warnings.is_empty(),
            "{:?}",
            document.summary.warnings
        );
        assert_eq!(
            std::fs::read_to_string(output.join("page-0002.md")).unwrap(),
            "region body\n"
        );
        let audit: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(output.join("page-0002.region-audit.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(audit["pipeline"], "region-native-v3");
        assert_eq!(audit["regions"].as_array().unwrap().len(), 1);
        assert_eq!(audit["regions"][0]["label"], "text");
        assert_eq!(audit["regions"][0]["has_block"], true);
        assert_eq!(audit["regions"][0]["finish"], "eos");
        // The page product carries the pipeline identity (the checkpoint
        // stores the compatibility hex-encoded, so read it back); the
        // native page does not.
        let committed = read_v6(&output, 2);
        let pipeline = committed
            .compatibility
            .ocr
            .expect("an OCR page")
            .page_pipeline
            .expect("the region-native identity");
        assert_eq!(pipeline.version, "region-native-v3");
        assert_eq!(pipeline.layout_model_id, "PP-DocLayoutV4_onnx");
        assert_eq!(
            (pipeline.image_min_tokens, pipeline.image_max_tokens),
            (144, 1280)
        );
        assert_eq!(pipeline.batch_depth, 4);
        assert_eq!(pipeline.image_placement, "in_prompt");
        assert!(
            read_v6(&output, 1).compatibility.ocr.is_none(),
            "a native page"
        );
        assert!(!output.join("page-0001.region-audit.json").exists());
        // The merged document carries the assembled page.
        let merged = std::fs::read_to_string(output.join("document.md")).unwrap();
        assert!(merged.contains("region body"), "{merged}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn per_document_telemetry_delta_isolates_contributions() {
        // Two OCR documents share one session; each document's delta covers
        // only its own tokens (snapshot - baseline, X1 semantics).
        let root = std::env::temp_dir().join(format!("ocrx-app-t067-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input_a = root.join("a.pdf");
        let input_b = root.join("b.pdf");
        std::fs::write(&input_a, b"a").unwrap();
        std::fs::write(&input_b, b"b").unwrap();
        let output_root = root.join("outs");
        let pdf = FakeMultiPdf;
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "doc a body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "doc b body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                &[input_a, input_b],
                &|input| {
                    let stem = input.file_stem().unwrap().to_string_lossy().into_owned();
                    output_root.join(stem)
                },
                &options,
                &mut { pdf },
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        // Each document's telemetry delta covers exactly its own submit (+1
        // generated token per page; the fake bumps one token per submit).
        let a = &outcome.documents[0];
        let b = &outcome.documents[1];
        assert_eq!(
            a.telemetry_delta
                .as_ref()
                .map(|delta| delta.generated_tokens),
            Some(1),
            "document A's delta covers only its own page"
        );
        assert_eq!(
            b.telemetry_delta
                .as_ref()
                .map(|delta| delta.generated_tokens),
            Some(1),
            "document B's delta covers only its own page (baseline advanced)"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn zero_decode_followup_document_reports_no_identity_blk9() {
        // BLK-9: doc A decodes and establishes the shared session; doc B is
        // fully reusable (seeded v6 checkpoint matching the session identity)
        // and must report NO identity/telemetry — matching its own single
        // run — with zero new submits.
        let root = std::env::temp_dir().join(format!("ocrx-app-blk9-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input_a = root.join("a.pdf");
        let input_b = root.join("b.pdf");
        std::fs::write(&input_a, b"a").unwrap();
        std::fs::write(&input_b, b"b").unwrap();
        let output_root = root.join("outs");
        // Seed doc B's page-1 v6 checkpoint BEFORE the run: content matches
        // the static identity so pre-compare passes and no decode happens.
        let b_out = output_root.join("b");
        std::fs::create_dir_all(&b_out).unwrap();
        std::fs::write(b_out.join("page-0001.md"), "seeded body").unwrap();
        std::fs::write(b_out.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = crate::test_support::v6_ocr(1);
        // The integrity digest must match the write-path algorithm:
        // artifact_sha256 over the md (+ referenced images; none here).
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&b_out.join("page-0001.md"), &b_out).unwrap();
        ocrx_output::write_v6(b_out.join("page-0001.checkpoint"), &checkpoint).unwrap();
        let pdf = FakeMultiPdf;
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "doc a body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            resume: true,
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                &[input_a, input_b],
                &|input| {
                    let stem = input.file_stem().unwrap().to_string_lossy().into_owned();
                    output_root.join(stem)
                },
                &options,
                &mut { pdf },
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(outcome.documents.len(), 2);
        let a = &outcome.documents[0];
        let b = &outcome.documents[1];
        // A decoded: identity present.
        assert!(a.identity.is_some(), "doc A decoded");
        // B fully reused: NO identity, NO telemetry — matches its single run.
        assert!(
            b.identity.is_none(),
            "B must not borrow A's session identity"
        );
        assert!(b.telemetry_delta.is_none());
        assert!(b.step_profile_delta.is_none());
        assert!(b.failure.is_none());
        // Zero new submits for B (only A's page decoded).
        // FakeSession core tracks captured across docs (shared service session).
        assert!(b_out.join("document.md").is_file());
        assert!(
            b_out.join("document.md").is_file(),
            "B merged its reused page"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn t1_json_files_written_on_success_and_absent_on_disabled_blk8() {
        let root = std::env::temp_dir().join(format!("ocrx-app-blk8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"x").unwrap();
        let output = root.join("out");
        let mut pdf = FakeMultiPdf;
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        session.set_step_profile(ocrx_inference_api::StepProfile {
            windows: 1,
            steps: 4,
            tokens: 9,
            ..ocrx_inference_api::StepProfile::default()
        });
        // A handle survives the move into the service (shared core) so the
        // second document below can queue its own program.
        let session_handle = session.clone();
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        // Enabled recorder: both files written.
        let recorder = ocrx_output::commit_profile::CommitRecorder::with_enabled(true);
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options,
                &mut pdf,
                &mut renderer,
                &mut service,
                &recorder,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert!(outcome.documents[0].failure.is_none());
        let step_json = std::fs::read_to_string(output.join("step-profile.json")).unwrap();
        assert!(step_json.starts_with("{\"schema_version\":1,\"windows\":1"));
        let commit_json = std::fs::read_to_string(output.join("commit-profile.json")).unwrap();
        assert!(commit_json.contains("\"schema_version\":1"));
        // Disabled recorder: commit profile absent. The fake queue was
        // consumed by the first run — push page 1 again so this second
        // document is a genuine SUCCESS (RBLK-2: a failed scan would now
        // suppress the step profile too, which is tested separately).
        let output2 = root.join("out2");
        session_handle.core.push(
            1,
            crate::window_tests::Program {
                text: "body 2".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let mut app2 = ScanApplication::new();
        let outcome2 = app2
            .run(
                &[input],
                &|_| output2.clone(),
                &options,
                &mut FakeMultiPdf,
                &mut FakeRenderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert!(outcome2.documents[0].failure.is_none());
        assert!(
            output2.join("step-profile.json").is_file(),
            "step channel independent of recorder"
        );
        assert!(
            !output2.join("commit-profile.json").exists(),
            "disabled recorder = no file"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn final_compare_mismatch_reprocesses_reused_and_pending_pages_blk2() {
        // BLK-2: page 1 is pre-compare-reusable (seeded v6 checkpoint with the
        // STATIC identity); page 2 is pending decode. The session's identity
        // DIFFERS from the static one (different profile) → the final compare
        // demotes page 1, and BOTH pages must decode under the new identity.
        // No page may vanish from the merged document.
        let root = std::env::temp_dir().join(format!("ocrx-app-blk2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"x").unwrap();
        let output = root.join("out");
        std::fs::create_dir_all(&output).unwrap();
        // Seed page 1: OCR checkpoint with the STATIC identity (matches
        // static_identity → pre-compare passes).
        std::fs::write(output.join("page-0001.md"), "seeded body").unwrap();
        std::fs::write(output.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = crate::test_support::v6_ocr(1);
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&output.join("page-0001.md"), &output).unwrap();
        ocrx_output::write_v6(output.join("page-0001.checkpoint"), &checkpoint).unwrap();
        // The session identity DIFFERS from the static one: batch_depth 16.
        let session = crate::window_tests::FakeSession::with_depth(16);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "redecoded page 1".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        session.core.push(
            2,
            crate::window_tests::Program {
                text: "decoded page 2".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let mut pdf = TwoPageOcrPdf;
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        // static_identity must report the batch_depth-8 identity (matching
        // the seeded checkpoint) so pre-compare passes; the session's
        // batch_depth-16 identity then demotes it at the final compare.
        service.static_override = Some(StaticInferenceIdentity::from_execution(
            &crate::test_support::identity(),
        ));
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            resume: true,
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                &[input],
                &|_| output.clone(),
                &options,
                &mut pdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        let document = &outcome.documents[0];
        assert!(document.failure.is_none(), "{:?}", document.failure);
        // BOTH pages decoded (2 submits): the demoted reuse page AND the
        // pending page.
        assert_eq!(
            document.summary.completed_pages, 2,
            "diagnostics: {:?} warnings: {:?}",
            document.summary.diagnostics, document.summary.warnings
        );
        assert!(output.join("page-0001.md").is_file());
        assert!(output.join("page-0002.md").is_file());
        let document_md = std::fs::read_to_string(output.join("document.md")).unwrap();
        assert!(document_md.contains("redecoded page 1"));
        assert!(document_md.contains("decoded page 2"));
        // The decoded pages carry the NEW identity (batch_depth 16).
        let new_checkpoint = ocrx_output::read_any(output.join("page-0001.checkpoint")).unwrap();
        match new_checkpoint {
            ocrx_output::CheckpointFile::V6(cp) => {
                assert_eq!(cp.compatibility.ocr.as_ref().unwrap().batch_depth, 16);
            }
            other => panic!("expected v6, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn t1_profile_files_suppressed_on_page_failure_rblk2() {
        // RBLK-2: cancel/failure zero-write — a page-level failure suppresses
        // both profile files even though the step channel has data and the
        // recorder is enabled.
        let root = std::env::temp_dir().join(format!("ocrx-app-rblk2-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"x").unwrap();
        let output = root.join("out");
        let mut pdf = FakeMultiPdf;
        // No queued program: the window decode AND the depth-1 fallback both
        // fail, so the page ends in a RecognizeFailed terminal.
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.set_step_profile(ocrx_inference_api::StepProfile {
            windows: 1,
            steps: 4,
            tokens: 9,
            ..ocrx_inference_api::StepProfile::default()
        });
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        let recorder = ocrx_output::commit_profile::CommitRecorder::with_enabled(true);
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options,
                &mut pdf,
                &mut renderer,
                &mut service,
                &recorder,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert!(
            outcome.documents[0].failure.is_none(),
            "a page-level failure is not a document failure"
        );
        assert_eq!(outcome.documents[0].summary.failed_pages, 1);
        assert!(
            !output.join("step-profile.json").exists(),
            "failed scan writes no step profile"
        );
        assert!(
            !output.join("commit-profile.json").exists(),
            "failed scan writes no commit profile"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    // --- M4.3 re-review 2026-12-03 BLOCK-2: auto-regions checkpoint sha ---

    /// Writes a valid route-A regions file (schema/model/revision/sha/pages)
    /// and returns its path.
    fn write_regions_file(dir: &Path, name: &str, source_sha: &str, page_count: u32) -> PathBuf {
        let path = dir.join(name);
        let pages: Vec<String> = (1..=page_count)
            .map(|page| format!(r#"{{"page":{page},"regions":[]}}"#))
            .collect();
        let json = format!(
            r#"{{"schema_version":1,"model_id":"{}","revision":"{}","source_pdf_sha256":"{source_sha}","pages":[{}]}}"#,
            ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID,
            ocrx_models::layout::PADDLE_LAYOUT_REVISION,
            pages.join(","),
        );
        std::fs::write(&path, json).unwrap();
        path
    }

    #[test]
    fn auto_regions_checkpoint_pins_the_resolved_regions_sha() {
        // Re-review BLOCK-2: the auto-mode marker (empty regions_path) must
        // resolve to the document's ACTUAL regions file and pin its sha256
        // into the checkpoint — never "" (which would let regions drift
        // silently reuse old products).
        let root = std::env::temp_dir().join(format!("ocrx-app-regsha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"pdf-bytes-auto-regions").unwrap();
        let output = root.join("out");
        std::fs::create_dir_all(output.join("regions")).unwrap();
        let input_sha = ocrx_primitives::sha256_file(&input).unwrap();
        let regions =
            write_regions_file(&output.join("regions"), "doc.regions.json", &input_sha, 1);
        let regions_sha = ocrx_primitives::sha256_file(&regions).unwrap();
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        // AUTO mode: the empty-path marker (CLI sets it after generation).
        let structure_reread = crate::compatibility::RereadOptions {
            layout_model_id: ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID.to_owned(),
            layout_assets_sha256: "assets-sha".to_owned(),
            regions_path: PathBuf::new(),
        };
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            structure_reread: Some(structure_reread),
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options,
                &mut FakeMultiPdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert!(outcome.documents[0].failure.is_none());
        let file = ocrx_output::read_any(output.join("page-0001.checkpoint")).unwrap();
        let ocrx_output::CheckpointFile::V6(checkpoint) = file else {
            panic!("expected v6 checkpoint");
        };
        let ocr = checkpoint.compatibility.ocr.as_ref().unwrap();
        assert_eq!(
            ocr.regions_sha256, regions_sha,
            "auto-mode checkpoint must pin the resolved file's sha (re-review BLOCK-2)"
        );
        assert!(!ocr.regions_sha256.is_empty());
        // Swapping the regions CONTENT under the same path must make the
        // stored page unreusable (regions drift -> Reprocess).
        let _ = write_regions_file(&output.join("regions"), "doc.regions.json", &input_sha, 1);
        std::fs::write(&regions, b"{\"drifted\":true}").unwrap();
        let drifted_sha = ocrx_primitives::sha256_file(&regions).unwrap();
        assert_ne!(drifted_sha, regions_sha);
        let side = crate::test_support::side();
        // The drifted sha would fail the plain pre-compare either way; the
        // important direction is that the OLD checkpoint never matches a run
        // serving the drifted file.
        let mut run_side = side;
        run_side.reread_rules_generation = crate::reread::REREAD_RULES_GENERATION;
        run_side.regions_sha256 = drifted_sha;
        let statik = StaticInferenceIdentity::from_execution(&identity());
        assert!(
            !ocrx_output::ocr_pre_compare(&checkpoint.compatibility, &statik, &run_side),
            "regions drift must invalidate the stored reread products"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn auto_regions_multi_doc_binds_each_document_to_its_own_file() {
        // Re-review BLOCK-2 (multi-doc): two documents sharing one auto-mode
        // run each pin THEIR OWN regions file's sha — no shared-path or
        // empty-sha fallback.
        let root = std::env::temp_dir().join(format!("ocrx-app-regsha2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input_a = root.join("a.pdf");
        let input_b = root.join("b.pdf");
        std::fs::write(&input_a, b"pdf-a-bytes").unwrap();
        std::fs::write(&input_b, b"pdf-b-bytes").unwrap();
        let out_a = root.join("outs").join("a");
        let out_b = root.join("outs").join("b");
        for output in [&out_a, &out_b] {
            std::fs::create_dir_all(output.join("regions")).unwrap();
        }
        let sha_a = ocrx_primitives::sha256_file(&input_a).unwrap();
        let sha_b = ocrx_primitives::sha256_file(&input_b).unwrap();
        let regions_a = write_regions_file(&out_a.join("regions"), "a.regions.json", &sha_a, 1);
        let regions_b = write_regions_file(&out_b.join("regions"), "b.regions.json", &sha_b, 1);
        let file_sha_a = ocrx_primitives::sha256_file(&regions_a).unwrap();
        let file_sha_b = ocrx_primitives::sha256_file(&regions_b).unwrap();
        assert_ne!(file_sha_a, file_sha_b);
        let session = crate::window_tests::FakeSession::with_depth(1);
        for text in ["doc a", "doc b"] {
            session.core.push(
                1,
                crate::window_tests::Program {
                    text: text.into(),
                    finish: ocrx_inference_api::FinishReason::Eos,
                },
            );
        }
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let structure_reread = crate::compatibility::RereadOptions {
            layout_model_id: ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID.to_owned(),
            layout_assets_sha256: "assets-sha".to_owned(),
            regions_path: PathBuf::new(),
        };
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            structure_reread: Some(structure_reread),
            ..DocumentOptions::default()
        };
        let outcome = app
            .run(
                &[input_a.clone(), input_b.clone()],
                &|input| {
                    let stem = input.file_stem().unwrap().to_string_lossy().into_owned();
                    root.join("outs").join(stem)
                },
                &options,
                &mut FakeMultiPdf,
                &mut renderer,
                &mut service,
                &CommitRecorder::disabled(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(outcome.documents.len(), 2);
        for (document, output, expected_sha) in [(0, &out_a, &file_sha_a), (1, &out_b, &file_sha_b)]
        {
            assert!(outcome.documents[document].failure.is_none());
            let file = ocrx_output::read_any(output.join("page-0001.checkpoint")).unwrap();
            let ocrx_output::CheckpointFile::V6(checkpoint) = file else {
                panic!("expected v6 checkpoint");
            };
            assert_eq!(
                checkpoint
                    .compatibility
                    .ocr
                    .as_ref()
                    .unwrap()
                    .regions_sha256,
                *expected_sha,
                "document {document} must pin ITS OWN regions file"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn t1_profile_write_failure_degrades_to_warning_rblk2() {
        // RBLK-2: a profile write failure must never abort the scan — the
        // debug channel degrades to a warning line and the scan still
        // succeeds (commit-profile.json is still written after the step
        // failure).
        let root =
            std::env::temp_dir().join(format!("ocrx-app-rblk2-wfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = root.join("doc.pdf");
        std::fs::write(&input, b"x").unwrap();
        let output = root.join("out");
        let mut pdf = FakeMultiPdf;
        let session = crate::window_tests::FakeSession::with_depth(1);
        session.core.push(
            1,
            crate::window_tests::Program {
                text: "body".into(),
                finish: ocrx_inference_api::FinishReason::Eos,
            },
        );
        session.set_step_profile(ocrx_inference_api::StepProfile {
            windows: 1,
            ..ocrx_inference_api::StepProfile::default()
        });
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        let recorder = ocrx_output::commit_profile::CommitRecorder::with_enabled(true);
        // Occupy the step-profile path with a DIRECTORY: the atomic write
        // (rename over it) fails, exercising the degrade path.
        std::fs::create_dir_all(output.join("step-profile.json")).unwrap();
        let outcome = app
            .run(
                std::slice::from_ref(&input),
                &|_| output.clone(),
                &options,
                &mut pdf,
                &mut renderer,
                &mut service,
                &recorder,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert!(
            outcome.documents[0].failure.is_none(),
            "a profile write failure must not fail the document"
        );
        assert_eq!(outcome.documents[0].summary.completed_pages, 1);
        assert!(output.join("commit-profile.json").is_file());
        assert!(
            output.join("step-profile.json").is_dir(),
            "the blocking directory was left alone, not replaced"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn t1_commit_recorder_resets_per_document_and_records_finalize_rblk2() {
        // RBLK-2: two documents decoding the SAME page number — each
        // commit-profile.json carries exactly one generation-1 row for page 1
        // (per-document reset isolation), and finalize_us is recorded (> 0).
        let root = std::env::temp_dir().join(format!("ocrx-app-rblk2-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input_a = root.join("a.pdf");
        let input_b = root.join("b.pdf");
        std::fs::write(&input_a, b"a").unwrap();
        std::fs::write(&input_b, b"b").unwrap();
        let output_root = root.join("outs");
        let mut pdf = FakeMultiPdf;
        let session = crate::window_tests::FakeSession::with_depth(1);
        // Both documents decode page 1: queue one program per document.
        for document in ["doc a body", "doc b body"] {
            session.core.push(
                1,
                crate::window_tests::Program {
                    text: document.into(),
                    finish: ocrx_inference_api::FinishReason::Eos,
                },
            );
        }
        let prepares = Rc::new(RefCell::new(0_usize));
        let mut service = FakeService {
            prepares: Rc::clone(&prepares),
            session,
            static_override: None,
            capability: None,
        };
        let mut renderer = FakeRenderer;
        let mut app = ScanApplication::new();
        let options = DocumentOptions {
            pdf_mode: "ocr".to_owned(),
            ..DocumentOptions::default()
        };
        let recorder = ocrx_output::commit_profile::CommitRecorder::with_enabled(true);
        let inputs = [input_a, input_b];
        let outcome = app
            .run(
                &inputs,
                &|input| output_root.join(input.file_stem().unwrap().to_string_lossy().as_ref()),
                &options,
                &mut pdf,
                &mut renderer,
                &mut service,
                &recorder,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(outcome.documents.len(), 2);
        for stem in ["a", "b"] {
            let commit_json =
                std::fs::read_to_string(output_root.join(stem).join("commit-profile.json"))
                    .unwrap();
            assert_eq!(
                commit_json.matches("\"page\":1,\"generation\":1").count(),
                1,
                "document {stem}: exactly one generation-1 row — recorder was reset"
            );
            assert!(
                commit_json.contains("\"finalize_us\":"),
                "document {stem}: finalize span recorded"
            );
            assert!(
                !commit_json.contains("\"finalize_us\":0"),
                "document {stem}: finalize_us must be non-zero after a real merge"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
