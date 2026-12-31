//! Windowed OCR orchestration (plan §4.1 scan/window.rs, T063): fixed
//! depth from the session identity, page-ordered fills with no dynamic
//! backfill, resume-page draining, batch-level depth-1 fallback, the
//! degeneration ladder, and mechanism-A window-atomic v6 commits.
//!
//! This is the session-driven port of the legacy `ScanService`
//! `run_pages_with_model` loop; the frozen behavior is identical except
//! that the request/response types come from the public inference API and
//! the checkpoints are v6.

use std::path::Path;

use ocrx_inference_api::{CapabilityProfile, InferenceSession};
use ocrx_output::{
    ScanCompatibility, ScanOcrSide, V6Checkpoint, V6Status, atomic_write, cleanup_full_page_images,
    commit_page_v6, read_any, write_render_audit, write_v6,
};
use ocrx_primitives::{CancellationToken, GenerationProgress};

use crate::ocr::artifacts::{RecognizeError, SessionRecognizer};
use crate::state::{
    DegenerationRetryStep, JobSummary, PageArtifactResult, PageDiagnostic, RenderAudit,
    RenderedPage,
};

/// Render port for the OCR pipeline (the legacy `PageRenderer` trait,
/// moved to the scan app): attempt-1 windows render plain; perturbed
/// re-renders stay available for future ladder adjustments.
pub trait PageRenderer {
    /// One-time availability check.
    ///
    /// # Errors
    ///
    /// Renderer-specific setup failure.
    fn preflight(&mut self) -> std::io::Result<()>;

    /// Renders one page at the configured DPI/budget.
    ///
    /// # Errors
    ///
    /// Rendering failure.
    fn render(&mut self, page: u32) -> std::io::Result<RenderedPage>;

    /// Renders a perturbed variant (future ladder rungs; the frozen table
    /// never uses it). Default: plain render.
    ///
    /// # Errors
    ///
    /// Rendering failure.
    fn render_perturbed(
        &mut self,
        page: u32,
        numerator: u32,
        denominator: u32,
    ) -> std::io::Result<RenderedPage> {
        let _ = (numerator, denominator);
        self.render(page)
    }

    /// Renders a raised-pixel-budget variant (B-M2.1/D-17, the M2 rung
    /// `2048@4096²`): the budgets relax the PRE-RASTER clamp for THIS
    /// retry attempt only; the model input keeps the frozen 2880² fit
    /// (spike-faithful supersampling shape, see render_direct_budgeted).
    /// Default: plain render — the retry path is the only consumer
    /// (normal pages keep the frozen 2880² budget, byte-identical renders).
    ///
    /// # Errors
    ///
    /// Rendering failure.
    fn render_budgeted(
        &mut self,
        page: u32,
        pixel_width_budget: u32,
        pixel_height_budget: u32,
    ) -> std::io::Result<RenderedPage> {
        let _ = (pixel_width_budget, pixel_height_budget);
        self.render(page)
    }
}

impl<T: PageRenderer + ?Sized> PageRenderer for Box<T> {
    fn preflight(&mut self) -> std::io::Result<()> {
        (**self).preflight()
    }

    fn render(&mut self, page: u32) -> std::io::Result<RenderedPage> {
        (**self).render(page)
    }
}

/// One window page at its terminal state.
pub(crate) enum TerminalPage {
    Committed {
        page: u32,
        image: RenderedPage,
        artifact: PageArtifactResult,
        attempts: u32,
        /// M4.3 D-71: per-page snapshot of the live structure-reread identity
        /// taken immediately after `apply_reread_gate` so a worker death on
        /// page `k` within a batched window never overwrites page `k-1`'s
        /// `availability="engine"` checkpoint.
        structure_identity: Option<ocrx_output::StructureRereadIdentity>,
    },
    RenderFailed {
        page: u32,
        cancelled: bool,
    },
    RecognizeFailed {
        page: u32,
        audit: Option<RenderAudit>,
        error: String,
    },
    /// Region-native pipeline: the structure stage failed on the page
    /// (`layout_failed`) — the page did not decode, sibling pages continue.
    LayoutFailed {
        page: u32,
        audit: Option<RenderAudit>,
        error: String,
    },
}

impl TerminalPage {
    fn page(&self) -> u32 {
        match self {
            Self::Committed { page, .. }
            | Self::RenderFailed { page, .. }
            | Self::RecognizeFailed { page, .. }
            | Self::LayoutFailed { page, .. } => *page,
        }
    }
}

enum SerialOutcome {
    RenderFailed { cancelled: bool },
    Terminal(Result<(RenderedPage, PageArtifactResult, u32), (Option<RenderAudit>, String)>),
}

/// Window-loop inputs shared across documents (multi-doc reuses one session
/// and one config; windows stay per-document).
pub struct WindowConfig<'a> {
    pub compatibility: &'a ScanCompatibility,
    /// M4.3 P2b-3 (D-71): live identity slot — the LAZY engine writes the
    /// verified identity here on spawn; committed pages pin it so
    /// engine-era products never reuse under another era. None = the
    /// eager/strict arm (the doc compat already carries the identity).
    pub structure_identity_slot:
        Option<std::rc::Rc<std::cell::RefCell<Option<ocrx_output::StructureRereadIdentity>>>>,
    pub resume: bool,
    pub keep_pages: bool,
    /// Ladder rung 3 gate (`--column-split-retry`, default on).
    pub column_split_enabled: bool,
    /// BLK-3: the user's output-token budget — rides EVERY request (single,
    /// window, retry, column split), not just the checkpoint identity.
    pub max_output_tokens: u32,
    /// O3-T15: the selected model's frozen pack prompt, riding every
    /// request construction site.
    pub prompt: &'static str,
    /// Root-cause plan SP-T01: optional boundary-sample JSONL sink
    /// (`OCRX_BOUNDARY_SAMPLES_OUT` wired by the CLI). `None` = disabled.
    pub boundary_samples_out: Option<std::path::PathBuf>,
    /// Option-a mitigation: the per-model degeneration ladder (ovisocr3
    /// runs the sampling rung first; ovisocr2 keeps the frozen order).
    pub ladder: &'static [DegenerationRetryStep],
    /// SP-T01 round-6: the effective base image-token grid (the mtmd
    /// context budget the runtime was loaded with) — recorded in boundary
    /// samples so grid differences can never pass as IDENTICAL.
    pub base_image_tokens: u32,
}

/// Runs the windowed OCR pipeline over the prepared session (T063).
///
/// # Errors
///
/// I/O failures from the commit path (per-page recognition failures are
/// recorded as diagnostics and do not abort).
#[allow(clippy::too_many_arguments)]
pub fn run_pages_with_session(
    session: &mut dyn InferenceSession,
    renderer: &mut dyn PageRenderer,
    page_numbers: &[u32],
    output_root: &Path,
    config: &WindowConfig<'_>,
    commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
    cancellation: &CancellationToken,
    heartbeat: &mut dyn FnMut(u32, GenerationProgress),
    arms: &mut crate::app::RereadArms<'_>,
) -> std::io::Result<JobSummary> {
    let root = output_root;
    std::fs::create_dir_all(root)?;
    // SP-T01: boundary instrumentation (disabled unless the sink is set).
    let boundary = crate::boundary::BoundaryRecorder::new(
        config.boundary_samples_out.clone(),
        &config.compatibility.input_sha256,
    );
    // The window depth is the ACTUAL identity value (never a device guess).
    let window_depth = session.identity().batch_depth.max(1);
    let mut completed = 0_u32;
    let mut failed = 0_u32;
    let mut truncated = 0_u32;
    let mut reread_tables = 0_u64;
    let mut reread_replaced = 0_u64;
    let mut degenerated = 0_u32;
    let mut think_blocks_stripped = 0_u64;
    let mut warnings = std::collections::BTreeSet::new();
    let mut diagnostics = Vec::new();
    // M4.3 D-71: sticky runtime worker-death latch for this document. Once
    // `EngineDown` is observed on page `k`, `k` and all subsequent pages commit
    // with `availability="degraded"` (`degraded_from_page=Some(k)`) and skip
    // further engine calls while still persisting `page-NNNN.trigger.json`.
    let mut degraded_runtime: Option<ocrx_output::StructureRereadIdentity> = None;

    let mut terminal: Vec<TerminalPage> = Vec::new();
    // Table-routing v2: per-page plans made post-render (pre-decode) and
    // consumed by the post-decode gate. Never populated on disarmed docs.
    let mut table_plans: std::collections::BTreeMap<
        u32,
        crate::ocr::table_routing::PageRoutingPlan,
    > = std::collections::BTreeMap::new();
    let mut cursor = 0usize;
    while cursor < page_numbers.len() {
        if cancellation.is_cancelled() {
            break;
        }
        // Start (or extend) a window: leading resume-skipped pages drain
        // one by one; live pages join until the window is full.
        let mut window: Vec<u32> = Vec::with_capacity(window_depth);
        while cursor < page_numbers.len() && window.len() < window_depth {
            let page = page_numbers[cursor];
            cursor += 1;
            let checkpoint_path = root.join(format!("page-{page:04}.checkpoint"));
            let mut skipped = false;
            if config.resume
                && let Ok(file) = read_any(&checkpoint_path)
            {
                // The window loop runs post-prepare: phase 1 derives the
                // static subset from THIS run's prepared compatibility (the
                // same resolution the checkpoints were written under) and
                // phase 2 is authoritative against the executing session
                // identity (RBLK-6/8). `statik: None` would reprocess every
                // OCR candidate at the pre-compare gate — real-model resume
                // re-ran the whole document before this was caught.
                let statik = config.compatibility.ocr.as_ref().map(|ocr| {
                    ocrx_inference_api::StaticInferenceIdentity::from_execution(&ocr.inference)
                });
                let context = crate::resume::ResumeContext {
                    input_sha256: &config.compatibility.input_sha256,
                    pdf: &config.compatibility.pdf,
                    side: &resume_side(config.compatibility),
                    statik: statik.as_ref(),
                    session_identity: Some(session.identity()),
                    has_pending_decode: true,
                };
                let disposition = crate::resume::classify(&file, root, &context);
                if matches!(disposition, crate::resume::PageDisposition::Reuse { .. }) {
                    let crate::resume::PageDisposition::Reuse {
                        think_blocks_stripped: count,
                        truncated: was_truncated,
                        warnings: page_warnings,
                    } = disposition
                    else {
                        unreachable!("just matched");
                    };
                    if was_truncated {
                        truncated += 1;
                    }
                    think_blocks_stripped += u64::from(count);
                    warnings.extend(page_warnings);
                    diagnostics.push(PageDiagnostic {
                        page,
                        status: "completed".to_owned(),
                        stage: "resume".to_owned(),
                        error_code: None,
                        message: None,
                        audit: None,
                        warnings: Vec::new(),
                    });
                    completed += 1;
                    skipped = true;
                }
            }
            if !skipped {
                window.push(page);
            }
        }
        // E2E seam: recognize-injected pages turn terminal before decode
        // (stage "recognize", error "recognition_failed" — identical to the
        // real recognize-failure shape); sibling pages continue.
        window.retain(|&page| match injected_inference_failure(page) {
            Some(error) => {
                terminal.push(TerminalPage::RecognizeFailed {
                    page,
                    audit: None,
                    error,
                });
                false
            }
            None => true,
        });
        // SP-T01: every non-empty window claims a sequential boundary id.
        let window_id = boundary.next_window();
        if window.is_empty() {
            if terminal.is_empty() {
                break;
            }
            commit_terminal(
                &terminal,
                root,
                config.compatibility,
                config.structure_identity_slot.as_ref(),
                commit_recorder,
                cancellation,
                &mut completed,
                &mut failed,
                &mut truncated,
                &mut degenerated,
                &mut think_blocks_stripped,
                &mut reread_tables,
                &mut reread_replaced,
                &mut warnings,
                &mut diagnostics,
            )?;
            terminal.clear();
            if cancellation.is_cancelled() {
                break;
            }
            continue;
        }

        // Depth 1: the true serial path (numerically identical to the
        // pre-batching loop, no window context allocated).
        if window.len() == 1 {
            let page = window[0];
            terminal.push(
                match serial_attempt_outcome(
                    session,
                    renderer,
                    root,
                    config,
                    commit_recorder,
                    &boundary,
                    window_id,
                    page,
                    1,
                    cancellation,
                    &mut |event| heartbeat(page, event),
                    arms,
                    &mut table_plans,
                )? {
                    SerialOutcome::RenderFailed { cancelled } => {
                        TerminalPage::RenderFailed { page, cancelled }
                    }
                    SerialOutcome::Terminal(outcome) => match outcome {
                        Ok((image, mut artifact, attempts)) => {
                            let structure_identity = apply_post_decode_gates(
                                page,
                                &image,
                                &mut artifact,
                                arms,
                                session,
                                config.max_output_tokens,
                                attempts,
                                config,
                                &mut degraded_runtime,
                                &mut warnings,
                                &mut table_plans,
                            )?;
                            TerminalPage::Committed {
                                page,
                                image,
                                artifact,
                                attempts,
                                structure_identity,
                            }
                        }
                        Err((audit, error)) => TerminalPage::RecognizeFailed { page, audit, error },
                    },
                },
            );
            if cancellation.is_cancelled() {
                // A cancelled window commits nothing (mechanism A).
                terminal.clear();
                break;
            }
            commit_terminal(
                &terminal,
                root,
                config.compatibility,
                config.structure_identity_slot.as_ref(),
                commit_recorder,
                cancellation,
                &mut completed,
                &mut failed,
                &mut truncated,
                &mut degenerated,
                &mut think_blocks_stripped,
                &mut reread_tables,
                &mut reread_replaced,
                &mut warnings,
                &mut diagnostics,
            )?;
            terminal.clear();
            continue;
        }

        // Attempt-1 renders in page order (a render failure is terminal
        // for that page, exactly like the serial loop).
        let mut images: Vec<(u32, RenderedPage)> = Vec::with_capacity(window.len());
        let mut render_failed: std::collections::BTreeMap<u32, bool> =
            std::collections::BTreeMap::new();
        for &page in &window {
            // T1: one render row per attempt-1 batch member.
            let generation = commit_recorder.begin_render(page);
            let render_started = std::time::Instant::now();
            let outcome = renderer.render(page);
            commit_recorder.record_render_wait(
                page,
                generation,
                u64::try_from(render_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            );
            match outcome {
                Ok(image) => images.push((page, image)),
                Err(_) => {
                    render_failed.insert(page, cancellation.is_cancelled());
                }
            }
        }

        // Table-routing v2 pre-decode stage: plan the routed regions and
        // white-out table boxes IN PLACE so the batched decode never
        // transcribes table bodies (crops stay in the plan, taken from the
        // pre-white-out pixels).
        if arms.table_routing.is_some() {
            for (page, image) in &mut images {
                if let Some(state) = arms.table_routing.as_mut() {
                    let plan = crate::ocr::table_routing::plan_page_routing(&mut **state, image)?;
                    crate::ocr::table_routing::white_out(image, &plan.white_out_boxes());
                    table_plans.insert(*page, plan);
                }
            }
        }

        // Batched attempt-1 recognition; results keyed by page.
        let mut batch_results: std::collections::BTreeMap<
            u32,
            Result<PageArtifactResult, RecognizeError>,
        > = std::collections::BTreeMap::new();
        if !images.is_empty() {
            let mut recognizer =
                SessionRecognizer::new(session, root, config.max_output_tokens, config.prompt);
            let results = recognizer.recognize_window(&images, cancellation, &mut |slot, event| {
                heartbeat(u32::try_from(slot).unwrap_or(u32::MAX), event);
            });
            for ((page, _), result) in images.iter().zip(results) {
                batch_results.insert(*page, result);
            }
            // SP-T01: one boundary sample per batched attempt-1 member.
            for (slot, (page, image)) in images.iter().enumerate() {
                if let Ok(artifact) = &batch_results[page] {
                    boundary.record(crate::boundary::BoundarySample {
                        schema_version: 2,
                        input_sha256: config.compatibility.input_sha256.clone(),
                        run_id: String::new(),
                        source: "scan",
                        page_number: *page,
                        page_index: page.saturating_sub(1),
                        attempt: 1,
                        window_id,
                        slot: u32::try_from(slot).unwrap_or(u32::MAX),
                        rgb8_len: image.rgb8.len(),
                        rgb8_sha256: ocrx_core::sha256(&image.rgb8),
                        prompt_sha256: ocrx_core::sha256(config.prompt.as_bytes()),
                        width: image.width,
                        height: image.height,
                        max_output_tokens: config.max_output_tokens,
                        base_image_tokens: config.base_image_tokens,
                        image_tokens_override: None,
                        retry_sampling: None,
                        outcome: if artifact.markdown.trim().is_empty() {
                            "empty"
                        } else {
                            "nonempty"
                        },
                    });
                }
            }
        }

        // Resolve the window. Batch-level failures rerun the whole window
        // single-stream; degenerated/truncated pages continue their ladder
        // single-stream; everything else is terminal as-is.
        for &page in &window {
            if let Some(cancelled) = render_failed.get(&page) {
                terminal.push(TerminalPage::RenderFailed {
                    page,
                    cancelled: *cancelled,
                });
                continue;
            }
            let Some(result) = batch_results.remove(&page) else {
                continue;
            };
            let artifact = match result {
                Ok(artifact) => artifact,
                Err(error) => {
                    if matches!(error, RecognizeError::WindowFailed(_)) {
                        // Depth-1 fallback for the whole window: every
                        // still-pending page reruns the serial path from
                        // attempt 1.
                        for pending in window.iter().copied() {
                            if render_failed.contains_key(&pending)
                                || terminal.iter().any(|entry| entry.page() == pending)
                            {
                                continue;
                            }
                            batch_results.remove(&pending);
                            terminal.push(
                                match serial_attempt_outcome(
                                    session,
                                    renderer,
                                    root,
                                    config,
                                    commit_recorder,
                                    &boundary,
                                    window_id,
                                    pending,
                                    1,
                                    cancellation,
                                    &mut |event| heartbeat(pending, event),
                                    arms,
                                    &mut table_plans,
                                )? {
                                    SerialOutcome::RenderFailed { cancelled } => {
                                        TerminalPage::RenderFailed {
                                            page: pending,
                                            cancelled,
                                        }
                                    }
                                    SerialOutcome::Terminal(outcome) => match outcome {
                                        Ok((image, mut artifact, attempts)) => {
                                            let structure_identity = apply_post_decode_gates(
                                                pending,
                                                &image,
                                                &mut artifact,
                                                arms,
                                                session,
                                                config.max_output_tokens,
                                                attempts,
                                                config,
                                                &mut degraded_runtime,
                                                &mut warnings,
                                                &mut table_plans,
                                            )?;
                                            TerminalPage::Committed {
                                                page: pending,
                                                image,
                                                artifact,
                                                attempts,
                                                structure_identity,
                                            }
                                        }
                                        Err((audit, msg)) => TerminalPage::RecognizeFailed {
                                            page: pending,
                                            audit,
                                            error: msg,
                                        },
                                    },
                                },
                            );
                        }
                        break;
                    }
                    terminal.push(TerminalPage::RecognizeFailed {
                        page,
                        audit: None,
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            if artifact.degenerated || artifact.truncated {
                // Q1.5/D-14: truncated window pages retry through the
                // ladder exactly like degenerated ones.
                match serial_attempt_outcome(
                    session,
                    renderer,
                    root,
                    config,
                    commit_recorder,
                    &boundary,
                    window_id,
                    page,
                    2,
                    cancellation,
                    &mut |event| heartbeat(page, event),
                    arms,
                    &mut table_plans,
                )? {
                    SerialOutcome::RenderFailed { cancelled } => {
                        terminal.push(TerminalPage::RenderFailed { page, cancelled });
                    }
                    SerialOutcome::Terminal(outcome) => match outcome {
                        Ok((image, mut retried, attempts)) => {
                            let structure_identity = apply_post_decode_gates(
                                page,
                                &image,
                                &mut retried,
                                arms,
                                session,
                                config.max_output_tokens,
                                attempts,
                                config,
                                &mut degraded_runtime,
                                &mut warnings,
                                &mut table_plans,
                            )?;
                            terminal.push(TerminalPage::Committed {
                                page,
                                image,
                                artifact: retried,
                                attempts,
                                structure_identity,
                            });
                        }
                        Err((audit, msg)) => terminal.push(TerminalPage::RecognizeFailed {
                            page,
                            audit,
                            error: msg,
                        }),
                    },
                }
            } else if let Some((_, image)) = images.iter().find(|(entry, _)| *entry == page) {
                let image = image.clone();
                let mut artifact = artifact;
                let structure_identity = apply_post_decode_gates(
                    page,
                    &image,
                    &mut artifact,
                    arms,
                    session,
                    config.max_output_tokens,
                    1,
                    config,
                    &mut degraded_runtime,
                    &mut warnings,
                    &mut table_plans,
                )?;
                terminal.push(TerminalPage::Committed {
                    page,
                    image,
                    artifact,
                    attempts: 1,
                    structure_identity,
                });
            }
        }

        // Window-atomic commit (mechanism A): a cancellation after the
        // window completed leaves zero commits and resume rescans it whole.
        if cancellation.is_cancelled() {
            terminal.clear();
            break;
        }
        commit_terminal(
            &terminal,
            root,
            config.compatibility,
            config.structure_identity_slot.as_ref(),
            commit_recorder,
            cancellation,
            &mut completed,
            &mut failed,
            &mut truncated,
            &mut degenerated,
            &mut think_blocks_stripped,
            &mut reread_tables,
            &mut reread_replaced,
            &mut warnings,
            &mut diagnostics,
        )?;
        terminal.clear();
    }

    // BLK-5: WITHOUT --keep-pages the full-page PNGs are dropped after the
    // merge (figure crops stay); with it, they are kept.
    if !config.keep_pages {
        let _ = cleanup_full_page_images(root, page_numbers);
    }

    Ok(JobSummary {
        selected_pages: u32::try_from(page_numbers.len()).unwrap_or(u32::MAX),
        completed_pages: completed,
        failed_pages: failed,
        truncated_pages: truncated,
        degenerated_pages: degenerated,
        think_blocks_stripped,
        tables_reread_total: reread_tables,
        replaced_total: reread_replaced,
        structure_reread_json: String::new(),
        warnings: warnings.into_iter().collect(),
        diagnostics,
        cancelled: cancellation.is_cancelled(),
    })
}

/// The tallies the region-native loop's commits accumulate into.
#[derive(Default)]
struct Tally {
    completed: u32,
    failed: u32,
    truncated: u32,
    degenerated: u32,
    think_blocks_stripped: u64,
    reread_tables: u64,
    reread_replaced: u64,
    warnings: std::collections::BTreeSet<String>,
    diagnostics: Vec<PageDiagnostic>,
}

impl Tally {
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        terminal: &[TerminalPage],
        root: &Path,
        config: &WindowConfig<'_>,
        commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
        cancellation: &CancellationToken,
    ) -> std::io::Result<()> {
        commit_terminal(
            terminal,
            root,
            config.compatibility,
            config.structure_identity_slot.as_ref(),
            commit_recorder,
            cancellation,
            &mut self.completed,
            &mut self.failed,
            &mut self.truncated,
            &mut self.degenerated,
            &mut self.think_blocks_stripped,
            &mut self.reread_tables,
            &mut self.reread_replaced,
            &mut self.warnings,
            &mut self.diagnostics,
        )
    }

    /// Folds in a whole-page summary (the D-9 fallback pages).
    fn fold(&mut self, summary: JobSummary) {
        self.completed += summary.completed_pages;
        self.failed += summary.failed_pages;
        self.truncated += summary.truncated_pages;
        self.degenerated += summary.degenerated_pages;
        self.think_blocks_stripped += summary.think_blocks_stripped;
        self.reread_tables += summary.tables_reread_total;
        self.reread_replaced += summary.replaced_total;
        self.warnings.extend(summary.warnings);
        self.diagnostics.extend(summary.diagnostics);
    }

    fn into_summary(self, selected_pages: u32, cancelled: bool) -> JobSummary {
        JobSummary {
            selected_pages,
            completed_pages: self.completed,
            failed_pages: self.failed,
            truncated_pages: self.truncated,
            degenerated_pages: self.degenerated,
            think_blocks_stripped: self.think_blocks_stripped,
            tables_reread_total: self.reread_tables,
            replaced_total: self.reread_replaced,
            structure_reread_json: String::new(),
            warnings: self.warnings.into_iter().collect(),
            diagnostics: self.diagnostics,
            cancelled,
        }
    }
}

/// Region-native page loop (plan §3, P1-4): one page at a time — render,
/// structure (layout detection + post-processing), plan, region decodes in
/// page-local batches, assembly, commit.
///
/// * A page whose plan is empty takes the whole-page path once (plan D-9):
///   nothing decodable was found, so the page gets exactly what the
///   whole-page pipeline produces for it — its product carries no region
///   audit. `arms` reach that path as given; the CLI admits region-native
///   only with the reread arms off.
/// * A page whose structure stage fails is `layout_failed`; siblings
///   continue.
/// * Pages run serially: the runtime batches the regions of one page (plan
///   D-4), so resuming from a page boundary reproduces every batch.
/// * A cancellation after a page's decodes commits nothing for that page
///   (mechanism A).
///
/// # Errors
///
/// I/O failures from the commit path (per-page failures are recorded as
/// diagnostics and do not abort).
#[allow(clippy::too_many_arguments)]
pub fn run_pages_region_native(
    session: &mut dyn InferenceSession,
    renderer: &mut dyn PageRenderer,
    source: &mut dyn crate::pipeline::LayoutSource,
    page_numbers: &[u32],
    output_root: &Path,
    config: &WindowConfig<'_>,
    profile: &CapabilityProfile,
    policy: &crate::pipeline::LabelPolicy,
    commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
    cancellation: &CancellationToken,
    heartbeat: &mut dyn FnMut(u32, GenerationProgress),
    merge_blocks: bool,
    official_crop: bool,
    arms: &mut crate::app::RereadArms<'_>,
) -> std::io::Result<JobSummary> {
    let root = output_root;
    std::fs::create_dir_all(root)?;
    let depth = profile.region_batch_depth.max(1);
    let guard = profile.region_repetition_guard;
    let image_budget = config
        .compatibility
        .ocr
        .as_ref()
        .and_then(|ocr| ocr.page_pipeline.as_ref())
        .map(|pipeline| [pipeline.image_min_tokens, pipeline.image_max_tokens]);
    let mut tally = Tally::default();
    let mut fallbacks = 0_u32;
    let mut cancelled = false;

    for &page in page_numbers {
        if cancellation.is_cancelled() {
            cancelled = true;
            break;
        }
        // T1: one render row per page, as on the whole-page path.
        let generation = commit_recorder.begin_render(page);
        let render_started = std::time::Instant::now();
        let render_outcome = renderer.render(page);
        commit_recorder.record_render_wait(
            page,
            generation,
            u64::try_from(render_started.elapsed().as_micros()).unwrap_or(u64::MAX),
        );
        let image = match render_outcome {
            Ok(image) => image,
            Err(_) => {
                tally.commit(
                    &[TerminalPage::RenderFailed {
                        page,
                        cancelled: cancellation.is_cancelled(),
                    }],
                    root,
                    config,
                    commit_recorder,
                    cancellation,
                )?;
                continue;
            }
        };
        let regions = match source.detect_regions(image.width, image.height, &image.rgb8) {
            Ok(regions) => regions,
            Err(error) => {
                tally.commit(
                    &[TerminalPage::LayoutFailed {
                        page,
                        audit: Some(image.audit),
                        error: error.to_string(),
                    }],
                    root,
                    config,
                    commit_recorder,
                    cancellation,
                )?;
                continue;
            }
        };
        // Phase 4 (D-6, appendix C.14): when the merge flag is on, the
        // official merge collapses adjacent text regions first — the plan
        // and the audit work on the collapsed list (a group's head carries
        // its folded members' stitched decode).
        let (regions, members) = if merge_blocks {
            let collapsed = crate::pipeline::merge_regions(
                &regions,
                "text",
                &["image", "table"],
                (image.width, image.height),
            );
            (collapsed.regions, collapsed.members)
        } else {
            let members = vec![Vec::new(); regions.len()];
            (regions, members)
        };
        let crop_rule = if official_crop {
            crate::pipeline::plan::CropRule::Official
        } else {
            crate::pipeline::plan::CropRule::D11
        };
        let plan = crate::pipeline::plan_page(
            &regions,
            &members,
            profile,
            policy,
            image.width,
            image.height,
            crop_rule,
        );
        if plan.is_empty() {
            let summary = run_pages_with_session(
                session,
                renderer,
                &[page],
                root,
                config,
                commit_recorder,
                cancellation,
                heartbeat,
                arms,
            )?;
            fallbacks += 1;
            tally.fold(summary);
            continue;
        }
        let decoded = crate::pipeline::RegionDecoder::new(session, page, depth, guard).decode(
            &plan,
            &image,
            policy,
            cancellation,
            &mut |event| heartbeat(page, event),
        );
        if cancellation.is_cancelled() {
            cancelled = true;
            break;
        }
        let artifact = region_native_artifact(
            page,
            &regions,
            &plan,
            &decoded,
            image.width,
            image.height,
            depth,
            image_budget,
        )?;
        tally.commit(
            &[TerminalPage::Committed {
                page,
                image,
                artifact,
                attempts: 1,
                structure_identity: None,
            }],
            root,
            config,
            commit_recorder,
            cancellation,
        )?;
    }

    // BLK-5: the full-page PNGs go after the merge unless --keep-pages.
    if !config.keep_pages {
        let _ = cleanup_full_page_images(root, page_numbers);
    }
    let mut warnings = std::mem::take(&mut tally.warnings);
    if fallbacks > 0 {
        warnings.insert(format!("page_pipeline_fallback:{fallbacks}"));
    }
    tally.warnings = warnings;
    Ok(tally.into_summary(
        u32::try_from(page_numbers.len()).unwrap_or(u32::MAX),
        cancelled || cancellation.is_cancelled(),
    ))
}

/// The artifact of a region-native page: the assembled markdown, the page
/// document parsed from it (the whole-page path's parser contract), the
/// region audit, and the raw region outputs for the `.raw` sidecar.
///
/// # Errors
///
/// A parser or serialization failure of the page document.
#[allow(clippy::too_many_arguments)]
fn region_native_artifact(
    page: u32,
    regions: &[ocrx_layout::postprocess::Region],
    plan: &crate::pipeline::PagePlan,
    decoded: &crate::pipeline::PageDecode,
    width: u32,
    height: u32,
    depth: u32,
    image_budget: Option<[u32; 2]>,
) -> std::io::Result<PageArtifactResult> {
    let markdown = decoded.markdown();
    // Regions were found but not one of them carried content: the same
    // empty-output rule as the whole-page path (never a clean success).
    let empty_output = decoded.blocks.iter().all(Option::is_none);
    let finish = if decoded.repetition_loop {
        "repetition_loop"
    } else if decoded.truncated {
        "max_tokens"
    } else {
        "eos"
    };
    let document = crate::ocr::parser::build_page_document(
        page,
        &markdown,
        finish,
        empty_output,
        false,
        usize::from(decoded.think_blocks_stripped > 0),
    )
    .map_err(|error| std::io::Error::other(format!("adapter: {error:?}")))?;
    let mut warnings = document
        .warnings
        .iter()
        .map(|warning| warning.as_str().to_owned())
        .collect::<Vec<_>>();
    let degenerated = document
        .warnings
        .iter()
        .any(|warning| matches!(warning, ocrx_core::PageWarning::Degenerated));
    warnings.extend(decoded.warnings.iter().cloned());
    if empty_output {
        warnings.push("empty_ocr_output".to_owned());
    }
    Ok(PageArtifactResult {
        regions_json: crate::pipeline::audit_json(
            page,
            width,
            height,
            depth,
            image_budget,
            regions,
            plan,
            decoded,
        ),
        png: None,
        page_json: document
            .to_json()
            .map_err(|error| std::io::Error::other(format!("serialize page: {error:?}")))?,
        markdown,
        truncated: decoded.truncated,
        degenerated,
        warnings,
        think_blocks_stripped: decoded.think_blocks_stripped,
        raw_output: crate::pipeline::raw_json(plan, decoded),
        reread_tables: 0,
        reread_replaced: 0,
        reread_detail_json: String::new(),
        trigger_state_json: String::new(),
    })
}

/// R2.6 golden gate: the ONLY arming point of the reread pipeline.
/// `provider` = `None` on the off path — the orchestration is never
/// constructed, so no reread request can exist (byte-identical off path by
/// construction). The decode rides the same session through the frozen
/// production decoder (TABLE_REREAD_V1 prompt, 1024 grid).
#[allow(clippy::too_many_arguments)]
fn apply_post_decode_gates(
    page: u32,
    image: &RenderedPage,
    artifact: &mut PageArtifactResult,
    arms: &mut crate::app::RereadArms<'_>,
    session: &mut dyn InferenceSession,
    max_output_tokens: u32,
    attempts: u32,
    config: &WindowConfig<'_>,
    degraded_runtime: &mut Option<ocrx_output::StructureRereadIdentity>,
    warnings: &mut std::collections::BTreeSet<String>,
    table_plans: &mut std::collections::BTreeMap<u32, crate::ocr::table_routing::PageRoutingPlan>,
) -> std::io::Result<Option<ocrx_output::StructureRereadIdentity>> {
    // Table-routing gate (paddleocr-vl route-B layout, v5): the pre-decode
    // plan (made post-render) is consumed here — planned crops decode
    // under their task tags and assemble IN PLACE (tables spliced at their
    // reading positions, formulas replacing same-ordinal $$ blocks, titles
    // gaining heading prefixes). Runs BEFORE the reread early-return so it
    // arms independently of the regions provider.
    //
    // v4 degeneration fallback: a page that STILL finished
    // degenerated/truncated after its ladder (the newspaper multi-column
    // class — whole-page transcription interleaves columns into garble and
    // loops) is re-decoded region-by-region and its markdown REPLACED by
    // the XY-cut reading-order assembly; the splice/titles path is skipped
    // (the assembly already carries tables/titles at their positions).
    //
    // v5 thin-output rescue: a page that finished CLEANLY but carries
    // almost no text (early-EOS under-generation on sparse/illustrated
    // pages — invisible to every ladder/degeneration signal) fires the
    // same fallback in ThinOutput mode: blank-page false positives die in
    // the detection pass, and the replacement is gated on the assembly
    // carrying strictly more text than the decode it replaces.
    if arms.table_routing.is_some()
        && let Some(plan) = table_plans.remove(&page)
    {
        let mut slanet = crate::ocr::table_routing::SlanetTableEngine::load_from_env()
            .unwrap_or_else(|error| {
                warnings.insert(format!("slanet_table_engine_load_failed: {error}"));
                None
            });
        let mut decoder = crate::ocr::table_routing::SessionRegionDecoder {
            session,
            max_output_tokens,
            page,
            prompts: arms.region_prompts,
            slanet: slanet.as_mut(),
        };
        let mut replaced = false;
        if plan.oversized_tables_skipped > 0 {
            warnings.insert(format!(
                "table_oversize_skipped:{}",
                plan.oversized_tables_skipped
            ));
        }
        let thin = crate::ocr::table_routing::is_suspiciously_thin(&artifact.markdown);
        // Experiment C measurement knob (env-gated, off by default, NOT a
        // user feature): force the region fallback on EVERY routed page to
        // measure region-wise decode vs whole-page decode on healthy pages.
        let force_regions = std::env::var("OCRX_REGION_FORCE").as_deref() == Ok("1");
        let mode = if !artifact.degenerated && !artifact.truncated && thin {
            Some(crate::ocr::table_routing::FallbackMode::ThinOutput)
        } else {
            None
        };
        if crate::ocr::table_routing::DEGENERATION_FALLBACK_ENABLED
            && (force_regions || artifact.degenerated || artifact.truncated || thin)
            && let Some(state) = arms.table_routing.as_mut()
        {
            let mode = mode.unwrap_or(crate::ocr::table_routing::FallbackMode::Degenerate);
            replaced = crate::ocr::table_routing::try_degeneration_fallback(
                page,
                image,
                &plan,
                artifact,
                &mut **state,
                &mut decoder,
                warnings,
                mode,
            )?;
        }
        if !replaced {
            crate::ocr::table_routing::apply_routing_plan(
                page,
                &plan,
                artifact,
                &mut decoder,
                warnings,
            )?;
        }
    }
    if arms.provider.is_none() {
        return Ok(degraded_runtime.clone().or_else(|| {
            config
                .structure_identity_slot
                .as_ref()
                .and_then(|slot| slot.borrow().clone())
        }));
    }
    // BLK-4 (plan D-18): a BAD page (retry-committed, attempts >= 2)
    // always triggers the reread — F1-F5 gate only the attempt-1 path.
    let always_trigger = attempts >= 2;
    // M4.2 dual arm (D-64): F1-F5 VLM reread only under the OLD flag; F6
    // SLANet reread only under the NEW flag (disjoint populations). Each
    // decoder is constructed only when its flag is on.
    let mut vlm_decoder = if arms.vlm_armed {
        Some(crate::ocr::artifacts::SessionTableDecoder::new(
            session,
            max_output_tokens,
            &format!("page-{page}-table-reread"),
        ))
    } else {
        None
    };
    let stats = crate::reread::apply_table_reread_with_state(
        image,
        artifact,
        page,
        arms,
        vlm_decoder.as_mut(),
        always_trigger,
        degraded_runtime.is_some(),
    )?;
    // BLK-6: per-table outcomes ride the artifact for the committed
    // sidecar (page-NNNN.reread.json) — page-level counters cannot
    // attribute multi-table pages.
    if !stats.detail.is_empty() {
        artifact.reread_detail_json = serde_json::to_string(&stats.detail)
            .map_err(|error| std::io::Error::other(format!("reread detail serialize: {error}")))?;
    }
    // M4.3 D-71 runtime worker death boundary: latch degraded identity from
    // the first `EngineDown` page onward and record a visible document warning.
    if stats.engine_down && degraded_runtime.is_none() {
        let base = config
            .structure_identity_slot
            .as_ref()
            .and_then(|slot| slot.borrow().clone())
            .or_else(|| {
                config
                    .compatibility
                    .ocr
                    .as_ref()
                    .and_then(|ocr| ocr.table_structure_reread.clone())
            });
        let mut degraded =
            ocrx_output::StructureRereadIdentity::degraded(base.as_ref(), "engine_down", page);
        if degraded.engine.is_empty() {
            crate::structure_engine::EXPECTED_ENGINE.clone_into(&mut degraded.engine);
        }
        if let Some(slot) = config.structure_identity_slot.as_ref() {
            *slot.borrow_mut() = Some(degraded.clone());
        }
        warnings.insert(format!(
            "table-structure reread degraded to off from page {page} (engine_down)"
        ));
        *degraded_runtime = Some(degraded);
    }
    let page_identity = degraded_runtime.clone().or_else(|| {
        config
            .structure_identity_slot
            .as_ref()
            .and_then(|slot| slot.borrow().clone())
    });
    Ok(page_identity)
}

/// The resume-side snapshot for the window-loop final compare (scan-side
/// fields are constant within the run; derived from the compatibility).
fn resume_side(compatibility: &ScanCompatibility) -> ScanOcrSide {
    match &compatibility.ocr {
        Some(ocr) => ScanOcrSide {
            prompt_id: ocr.prompt_id.clone(),
            prompt_version: ocr.prompt_version.clone(),
            prompt_schema_version: ocr.prompt_schema_version,
            dpi: ocr.dpi,
            max_image_tokens: ocr.max_image_tokens,
            max_output_tokens: ocr.max_output_tokens,
            context_size: ocr.context_size,
            pixel_width_budget: ocr.pixel_width_budget,
            pixel_height_budget: ocr.pixel_height_budget,
            page_parser_version: ocr.page_parser_version.clone(),
            table_reread: ocr.table_reread,
            formula_reread: ocr.formula_reread,
            layout_model_id: ocr.layout_model_id.clone(),
            layout_model_assets_sha256: ocr.layout_model_assets_sha256.clone(),
            reread_prompt_version: ocr.reread_prompt_version.clone(),
            reread_rules_generation: ocr.reread_rules_generation,
            table_structure_reread: ocr.table_structure_reread.clone(),
            regions_sha256: ocr.regions_sha256.clone(),
            table_routing_model_id: ocr.table_routing_model_id.clone(),
            table_routing_assets_sha256: ocr.table_routing_assets_sha256.clone(),
            table_routing_pipeline: ocr.table_routing_pipeline.clone(),
            page_pipeline: ocr.page_pipeline.clone(),
        },
        None => ScanOcrSide {
            prompt_id: String::new(),
            prompt_version: String::new(),
            prompt_schema_version: 0,
            dpi: 0,
            max_image_tokens: 0,
            max_output_tokens: 0,
            context_size: 0,
            pixel_width_budget: 0,
            pixel_height_budget: 0,
            page_parser_version: String::new(),
            table_reread: false,
            formula_reread: false,
            layout_model_id: String::new(),
            layout_model_assets_sha256: String::new(),
            reread_prompt_version: String::new(),
            reread_rules_generation: 0,
            table_structure_reread: None,
            regions_sha256: String::new(),
            table_routing_model_id: String::new(),
            table_routing_assets_sha256: String::new(),
            table_routing_pipeline: String::new(),
            page_pipeline: None,
        },
    }
}

/// Single-page attempt machine (Q1.4a): attempt 1 plain greedy; attempts
/// 2..=4 walk the frozen ladder (2048 grid → penalty chain → column split,
/// gated). Truncated pages enter the ladder too (Q1.5/D-14). Each attempt's
/// render passes through the table-routing pre-decode stage when armed
/// (plan + white-out; the accepted attempt's plan is what post-decode
/// consumes).
///
/// # Errors
///
/// Table-routing layout failures propagate (same degrade semantics as the
/// post-decode gate).
#[allow(clippy::too_many_arguments)]
fn serial_attempt_outcome(
    session: &mut dyn InferenceSession,
    renderer: &mut dyn PageRenderer,
    root: &Path,
    config: &WindowConfig<'_>,
    commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
    boundary: &crate::boundary::BoundaryRecorder,
    window_id: u32,
    page: u32,
    start_attempt: u32,
    cancellation: &CancellationToken,
    heartbeat: &mut dyn FnMut(GenerationProgress),
    arms: &mut crate::app::RereadArms<'_>,
    table_plans: &mut std::collections::BTreeMap<u32, crate::ocr::table_routing::PageRoutingPlan>,
) -> std::io::Result<SerialOutcome> {
    let mut attempts = start_attempt.saturating_sub(1);
    loop {
        attempts += 1;
        // The per-model ladder carries every rung's grid override
        // explicitly — ovisocr2's walk-wide 2048 contract (B-M2.3) lives in
        // the ladder table itself; ovisocr3's sampling-first rungs keep
        // image_tokens None. Attempt 1 stays the plain 1024 decode.
        let step: Option<&DegenerationRetryStep> = if attempts == 1 {
            None
        } else {
            let ladder_index = usize::try_from(attempts - 2).unwrap_or(usize::MAX);
            config.ladder.get(ladder_index)
        };
        // T1: the caller-side render wait is the recorder's R input; every
        // attempt (retry perturbations included) gets its own row.
        let generation = commit_recorder.begin_render(page);
        let render_started = std::time::Instant::now();
        let image = match step.and_then(|rung| rung.perturbed) {
            Some((numerator, denominator)) => {
                renderer.render_perturbed(page, numerator, denominator)
            }
            _ => {
                // BLK-5 (review 2026-11-18): the budget comes from the
                // CURRENT rung's effective config — never the attempt
                // count. OvisOCR2's ladder carries the adjudicated
                // walk-wide (4096, 4096) on every retry rung (B-M2.3
                // supersampling); OvisOCR3's rungs carry None and keep the
                // plain render main froze for them.
                match step.and_then(|rung| rung.render_budget) {
                    Some((width_budget, height_budget)) => {
                        renderer.render_budgeted(page, width_budget, height_budget)
                    }
                    None => renderer.render(page),
                }
            }
        };
        commit_recorder.record_render_wait(
            page,
            generation,
            u64::try_from(render_started.elapsed().as_micros()).unwrap_or(u64::MAX),
        );
        let mut image = match image {
            Ok(image) => image,
            Err(_) => {
                return Ok(SerialOutcome::RenderFailed {
                    cancelled: cancellation.is_cancelled(),
                });
            }
        };
        // Table-routing v2 pre-decode stage on EVERY attempt (each retry
        // render re-plans; the accepted attempt's plan is what post-decode
        // consumes).
        if let Some(state) = arms.table_routing.as_mut() {
            let plan = crate::ocr::table_routing::plan_page_routing(&mut **state, &image)?;
            crate::ocr::table_routing::white_out(&mut image, &plan.white_out_boxes());
            table_plans.insert(page, plan);
        }
        let mut recognizer =
            SessionRecognizer::new(session, root, config.max_output_tokens, config.prompt);
        // Rung 3 (column split) is gated by the CLI switch; a closed gate
        // exhausts the ladder for the page.
        // `step`/`recognized` are the ladder attempt pair.
        #[allow(clippy::similar_names)]
        let recognized_outcome = match step {
            Some(rung) if rung.column_split && config.column_split_enabled => recognizer
                .recognize_column_split(
                    page,
                    &image,
                    step.and_then(|rung| rung.image_tokens),
                    cancellation,
                    heartbeat,
                ),
            Some(rung) if rung.column_split => Err(RecognizeError::Failed(std::io::Error::other(
                "column split disabled",
            ))),
            Some(rung) => recognizer.recognize_retry(page, &image, rung, cancellation, heartbeat),
            None => recognizer.recognize(page, &image, cancellation, heartbeat),
        };
        match recognized_outcome {
            Ok(artifact) => {
                // SP-T01: one boundary sample per attempt (identity schema,
                // plan v1.2 — the bytes actually fed to the runtime).
                boundary.record(crate::boundary::BoundarySample {
                    schema_version: 2,
                    input_sha256: config.compatibility.input_sha256.clone(),
                    run_id: String::new(),
                    source: "scan",
                    page_number: page,
                    page_index: page.saturating_sub(1),
                    attempt: attempts,
                    window_id,
                    slot: 0,
                    rgb8_len: image.rgb8.len(),
                    rgb8_sha256: ocrx_core::sha256(&image.rgb8),
                    prompt_sha256: ocrx_core::sha256(config.prompt.as_bytes()),
                    width: image.width,
                    height: image.height,
                    max_output_tokens: config.max_output_tokens,
                    base_image_tokens: config.base_image_tokens,
                    image_tokens_override: step.and_then(|rung| rung.image_tokens),
                    retry_sampling: step
                        .and_then(|rung| rung.sampling)
                        .map(|sampling| (sampling.repeat_penalty_milli, sampling.penalty_window)),
                    outcome: if artifact.markdown.trim().is_empty() {
                        "empty"
                    } else {
                        "nonempty"
                    },
                });
                // Q1.5/D-14: pure truncation enters the ladder too.
                let ladder_worthy = artifact.degenerated || artifact.truncated;
                if ladder_worthy && attempts <= config.ladder.len() as u32 {
                    continue;
                }
                return Ok(SerialOutcome::Terminal(Ok((image, artifact, attempts))));
            }
            Err(error) => {
                return Ok(SerialOutcome::Terminal(Err((
                    Some(image.audit),
                    error.to_string(),
                ))));
            }
        }
    }
}

/// Mechanism-A window-atomic commit (v6): nothing commits until every
/// window page reached a terminal state; a cancelled window commits zero.
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_terminal(
    terminal: &[TerminalPage],
    root: &Path,
    compatibility: &ScanCompatibility,
    structure_identity_slot: Option<
        &std::rc::Rc<std::cell::RefCell<Option<ocrx_output::StructureRereadIdentity>>>,
    >,
    commit_recorder: &ocrx_output::commit_profile::CommitRecorder,
    cancellation: &CancellationToken,
    completed: &mut u32,
    failed: &mut u32,
    truncated: &mut u32,
    degenerated: &mut u32,
    think_blocks_stripped: &mut u64,
    reread_tables: &mut u64,
    reread_replaced: &mut u64,
    warnings: &mut std::collections::BTreeSet<String>,
    diagnostics: &mut Vec<PageDiagnostic>,
) -> std::io::Result<()> {
    for entry in terminal {
        match entry {
            TerminalPage::Committed {
                page,
                image,
                artifact,
                attempts,
                structure_identity,
            } => {
                let page = *page;
                let attempts = *attempts;
                let mut artifact_warnings = artifact.warnings.clone();
                if image.audit.scaled
                    && !artifact_warnings
                        .iter()
                        .any(|warning| warning == "render_scaled")
                {
                    artifact_warnings.push("render_scaled".to_owned());
                }
                if artifact.truncated {
                    *truncated += 1;
                }
                if artifact.degenerated {
                    *degenerated += 1;
                }
                *think_blocks_stripped += u64::from(artifact.think_blocks_stripped);
                *reread_tables += artifact.reread_tables as u64;
                *reread_replaced += artifact.reread_replaced as u64;
                warnings.extend(artifact_warnings.iter().cloned());
                write_render_audit(root, page, image.audit)?;
                // M4.1 (F6): per-region reread outcomes — persisted whenever
                // the F6 branch ran (zero-table-block pages), including the
                // all-rejected case (attribution matters for the spike).
                if !artifact.reread_detail_json.is_empty() {
                    atomic_write(
                        root.join(format!("page-{page:04}.reread.json")),
                        artifact.reread_detail_json.as_bytes(),
                    )?;
                }
                // M4.3 P2b-3 (D-71): the pre-reread trigger qualification
                // summary — the resume state machine's availability-flip
                // classifier consumes this instead of inferring from the
                // post-rescue products.
                if !artifact.trigger_state_json.is_empty() {
                    atomic_write(
                        root.join(format!("page-{page:04}.trigger.json")),
                        artifact.trigger_state_json.as_bytes(),
                    )?;
                }
                // Region-native page pipeline: the page's region audit rides
                // the commit like the reread sidecars. A page that took the
                // whole-page path under a region-native identity (the D-9
                // fallback) leaves no audit — a stale one from an earlier
                // run must not survive it.
                if !artifact.regions_json.is_empty() {
                    atomic_write(
                        root.join(crate::pipeline::region_audit_name(page)),
                        artifact.regions_json.as_bytes(),
                    )?;
                } else if compatibility
                    .ocr
                    .as_ref()
                    .is_some_and(|ocr| ocr.page_pipeline.is_some())
                {
                    let _ =
                        std::fs::remove_file(root.join(crate::pipeline::region_audit_name(page)));
                }
                // Raw-output sidecar: preserved whenever the page
                // degenerated or lost text to repetition cleaning.
                let raw_pointer = if artifact.degenerated
                    || artifact_warnings
                        .iter()
                        .any(|warning| warning == "repetition_removed")
                {
                    let name = format!("page-{page:04}.raw");
                    atomic_write(root.join(&name), artifact.raw_output.as_bytes())?;
                    Some(name)
                } else {
                    None
                };
                // M4.3 P2b-3 / D-71: pin THIS page's snapshotted live identity
                // (engine or degraded{reason, from_page}) so pre-death pages in
                // a batched window keep `availability="engine"` while pages at
                // and after worker death commit as `availability="degraded"`.
                let mut page_compatibility = compatibility.clone();
                let resolved_structure_identity = structure_identity
                    .clone()
                    .or_else(|| structure_identity_slot.and_then(|slot| slot.borrow().clone()));
                if let Some(identity) = resolved_structure_identity {
                    if let Some(ocr) = page_compatibility.ocr.as_mut() {
                        ocr.table_structure_reread = Some(identity);
                        // P2b-3 BLOCK-2 fix: pin the generation alongside
                        // the identity — without it lazy-doc checkpoints
                        // carry gen 0 while the resume side expects 5,
                        // forcing full reprocess of rescued documents.
                        ocr.reread_rules_generation = crate::reread::REREAD_RULES_GENERATION;
                    }
                }
                let checkpoint = V6Checkpoint {
                    rescued_by: None,
                    page_number: page,
                    status: V6Status::Complete,
                    compatibility: page_compatibility,
                    output_sha256: String::new(),
                    truncated: artifact.truncated,
                    degenerated: artifact.degenerated,
                    attempts,
                    raw: raw_pointer,
                    warnings: artifact_warnings.clone(),
                    think_blocks_stripped: artifact.think_blocks_stripped,
                    audit: Some(image.audit),
                };
                // T1: the write span covers the atomic writes through the
                // checkpoint rename inside commit_page_v6.
                let write_started = std::time::Instant::now();
                // BLK-1: the full-page PNG is the terminal render's real
                // bytes — pre-encoded artifact bytes when a fake supplies
                // them, otherwise a synchronous encode of this attempt's
                // rgb8 (a retry commit can never reuse an earlier
                // attempt's image because the terminal image rides the
                // terminal entry).
                // RBLK-4: an encode error is a page-level failure (frozen
                // surface) — never a scan I/O abort; the remaining terminal
                // pages still commit.
                let png_bytes = match artifact.png.as_ref() {
                    Some(bytes) if !bytes.is_empty() => bytes.clone(),
                    _ => match encode_page_png(image) {
                        Ok(bytes) => bytes,
                        Err(encode_error) => {
                            *failed += 1;
                            commit_recorder.mark_terminal(page);
                            diagnostics.push(PageDiagnostic {
                                page,
                                status: "failed".to_owned(),
                                stage: "recognize".to_owned(),
                                error_code: Some("recognition_failed".to_owned()),
                                message: Some(format!("page recognition failed: {encode_error}")),
                                audit: Some(image.audit),
                                warnings: Vec::new(),
                            });
                            continue;
                        }
                    },
                };
                commit_recorder.record_png_encode(
                    page,
                    u64::try_from(write_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
                match commit_page_v6(
                    root,
                    page,
                    &png_bytes,
                    &artifact.markdown,
                    &artifact.page_json,
                    &checkpoint,
                ) {
                    Ok(()) => {
                        commit_recorder.record_commit_write(
                            page,
                            u64::try_from(write_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                        );
                        commit_recorder.mark_terminal(page);
                        diagnostics.push(PageDiagnostic {
                            page,
                            status: "completed".to_owned(),
                            stage: "commit".to_owned(),
                            error_code: None,
                            message: None,
                            audit: Some(image.audit),
                            warnings: artifact_warnings.clone(),
                        });
                        *completed += 1;
                    }
                    Err(error) => {
                        *failed += 1;
                        diagnostics.push(PageDiagnostic {
                            page,
                            status: "failed".to_owned(),
                            stage: "commit".to_owned(),
                            error_code: Some("recognition_failed".to_owned()),
                            message: Some(format!("page commit failed: {error}")),
                            audit: Some(image.audit),
                            warnings: Vec::new(),
                        });
                    }
                }
            }
            TerminalPage::RenderFailed { page, cancelled } => {
                let page = *page;
                let cancelled = *cancelled;
                commit_recorder.mark_terminal(page);
                if !cancelled {
                    *failed += 1;
                }
                diagnostics.push(PageDiagnostic {
                    page,
                    status: if cancelled {
                        "cancelled".to_owned()
                    } else {
                        "failed".to_owned()
                    },
                    stage: "render".to_owned(),
                    error_code: Some("render_failed".to_owned()),
                    message: Some("page rendering failed".to_owned()),
                    audit: None,
                    warnings: Vec::new(),
                });
            }
            TerminalPage::RecognizeFailed { page, audit, error } => {
                let page = *page;
                let audit = *audit;
                let cancelled = cancellation.is_cancelled();
                commit_recorder.mark_terminal(page);
                if !cancelled {
                    *failed += 1;
                }
                diagnostics.push(PageDiagnostic {
                    page,
                    status: if cancelled {
                        "cancelled".to_owned()
                    } else {
                        "failed".to_owned()
                    },
                    stage: "recognize".to_owned(),
                    error_code: Some("recognition_failed".to_owned()),
                    message: Some(format!("page recognition failed: {error}")),
                    audit,
                    warnings: Vec::new(),
                });
            }
            TerminalPage::LayoutFailed { page, audit, error } => {
                let page = *page;
                let audit = *audit;
                let cancelled = cancellation.is_cancelled();
                commit_recorder.mark_terminal(page);
                if !cancelled {
                    *failed += 1;
                }
                diagnostics.push(PageDiagnostic {
                    page,
                    status: if cancelled {
                        "cancelled".to_owned()
                    } else {
                        "failed".to_owned()
                    },
                    stage: "layout".to_owned(),
                    error_code: Some("layout_failed".to_owned()),
                    message: Some(format!("page layout detection failed: {error}")),
                    audit,
                    warnings: Vec::new(),
                });
            }
        }
    }
    Ok(())
}

/// Injects a real inference failure for `page` when
/// `OCRX_E2E_INJECT_INFERENCE_FAIL_PAGE` matches (the W3.3 real-model fault
/// seam, wired to the refactored recognition entry: an injected page turns
/// terminal at recognize BEFORE decode and never reaches the model).
fn injected_inference_failure(page: u32) -> Option<String> {
    let value = std::env::var("OCRX_E2E_INJECT_INFERENCE_FAIL_PAGE").ok()?;
    let matches = value
        .parse::<u32>()
        .ok()
        .filter(|injected| *injected > 0)
        .is_some_and(|injected| injected == page);
    matches.then(|| "injected inference failure".to_owned())
}

/// Encodes one rendered page's RGB8 into PNG bytes (synchronous commit-path
/// fallback for the retired async encode pipeline; phase-4 W3 semantics:
/// the bytes belong to the terminal render recorded in the entry).
pub(crate) fn encode_page_png(image: &RenderedPage) -> std::io::Result<Vec<u8>> {
    let img = image::RgbImage::from_raw(image.width, image.height, image.rgb8.clone())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGB8 page"))?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let bytes = cursor.into_inner();
    if bytes.is_empty() {
        return Err(std::io::Error::other("png encoder produced empty output"));
    }
    Ok(bytes)
}

/// Writes a pending-OCR checkpoint from the scan side (native fallback and
/// queue handoff); the checkpoint carries the document's compatibility —
/// the executing identity is written when the page actually decodes.
///
/// # Errors
///
/// Underlying I/O errors.
pub fn write_pending_ocr(
    root: &Path,
    page: u32,
    compatibility: &ScanCompatibility,
    reason: &str,
) -> std::io::Result<()> {
    write_v6(
        root.join(format!("page-{page:04}.checkpoint")),
        &V6Checkpoint {
            rescued_by: None,
            page_number: page,
            status: V6Status::PendingOcr,
            compatibility: compatibility.clone(),
            output_sha256: String::new(),
            truncated: false,
            degenerated: false,
            attempts: 1,
            raw: None,
            warnings: vec![reason.to_owned()],
            think_blocks_stripped: 0,
            audit: None,
        },
    )
}
