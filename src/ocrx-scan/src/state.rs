//! Page lifecycle, queues, progress, and the degeneration ladder table
//! (plan §4.1 scan/state.rs + ladder table Q1.4a).
//!
//! Copied from the legacy `ocrx-output` scan-service layer (T051
//! copy-first): the state machine, queue merges, and the frozen ladder are
//! scan-application data. The legacy originals stay in `ocrx-output` until
//! T088. `RetrySampling` comes from the inference API — the scan never
//! references runtime types.

use ocrx_inference_api::{AdapterId, RetrySampling};
use ocrx_primitives::CancellationToken;
use std::io;

// The render audit is an output-persistence type (checkpoint fragment);
// the scan consumes it by value.
pub use ocrx_output::PageDiagnostic;
pub use ocrx_output::RenderAudit;

/// One degeneration-retry rung (quality plan Q1.4a): the render and decode
/// variant the attempt uses. `None` fields mean plain; at most one decode
/// override per rung in the frozen tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DegenerationRetryStep {
    /// Perturbed render ratio (numerator, denominator); `None` renders plain.
    pub perturbed: Option<(u32, u32)>,
    /// MTMD token-grid override for the decode (Q1.4c, e.g. 2048).
    pub image_tokens: Option<u32>,
    /// Ordered `repeat_penalty -> greedy` decode chain (Q1.2, D-13).
    pub sampling: Option<RetrySampling>,
    /// Q1.1c candidate C (D-10): whitespace-valley column-split pass - the
    /// page is re-decoded per detected column band and the band markdowns
    /// merge in reading order. The heaviest rung: final position only.
    pub column_split: bool,
    /// B-M2.1 (D-17): render pixel budget override as a (width, height)
    /// square — the M2 rung re-rasterizes the page at the raised 4096²
    /// clamp, then the model input keeps the frozen 2880² fit
    /// (supersampling; B-M2.3 diag confirmed the raster-only semantics).
    /// Retry-path-only: normal pages never see a raised budget. `None`
    /// keeps the default budget.
    pub render_budget: Option<(u32, u32)>,
}

impl DegenerationRetryStep {
    /// Plain-render + plain-decode perturbation rung (kept for future
    /// ladder adjustments; not part of the frozen table).
    #[must_use]
    pub const fn perturbed(numerator: u32, denominator: u32) -> Self {
        Self {
            perturbed: Some((numerator, denominator)),
            image_tokens: None,
            sampling: None,
            column_split: false,
            render_budget: None,
        }
    }
}

/// Degeneration retry ladder (Q1.4a frozen composition + B-M2.1/D-17 M2
/// rung; the perturbation rungs were excluded by measured data: 0 escapes
/// as baseline and as tail rungs, dropping them cuts worst-case retry cost
/// 40% with zero outcome change; the M2 rung `2048@4096²` was adjudicated
/// strong-GO on the 68 over-budget page spike: 55.9% flag escape, 37/38
/// true rescues, 0 regressions). Rungs in order from attempt 2 on: plain
/// 1024 → 2048@2880² → penalty → 2048@4096² → column split;
/// attempt cap = 1 + len = 5.
pub const DEGENERATION_RETRY_LADDER: &[DegenerationRetryStep] = &[
    // B-M2.3 walk-wide contract (spike-faithful, ovisocr2-scoped): every
    // retry decode rides the 2048 grid AND the raised raster budget —
    // carried explicitly per rung so the ovisocr3 sampling-first ladder
    // (which needs image_tokens/render_budget None) stays untouched.
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: Some(2048),
        sampling: None,
        column_split: false,
        render_budget: Some((4096, 4096)),
    },
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: Some(2048),
        sampling: Some(RetrySampling {
            repeat_penalty_milli: 1_200,
            penalty_window: 64,
        }),
        column_split: false,
        render_budget: Some((4096, 4096)),
    },
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: Some(2048),
        sampling: None,
        column_split: false,
        render_budget: Some((4096, 4096)),
    },
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: Some(2048),
        sampling: None,
        column_split: true,
        render_budget: Some((4096, 4096)),
    },
];

/// Frozen attempts range written to checkpoints: 1 + ladder length (Q1.4a).
pub const ATTEMPTS_MAX: u32 = 1 + DEGENERATION_RETRY_LADDER.len() as u32;

/// The OvisOCR3 ladder order (plan option-a mitigation, 2026-11-15; rung-2
/// swapped per the o3-degeneration-escape spike, 2026-12-05): the sampling
/// rung leads because OvisOCR3's known failure mode — deterministic blank
/// greedy output on dense pages — is recovered by the repeat-penalty chain,
/// while the former 2048-grid rung was a no-op there (the per-model base
/// budget is already 2048; E1 evidence: re-render bytes are identical and
/// only the sampling change recovers). The spike's frozen matrix
/// (`docs/develop/spike-assets/o3-escape-spike-s2-1-record.json`) showed the
/// half-size ratio resample escapes the pages the sampling rung cannot
/// (upsampled low-res sources: textbook/newspaper/financial-disclosure
/// classes), so the no-op grid rung is replaced by the 1:2 perturbed-ratio
/// rung — same 3-rung ladder, same effective attempts cap (1 + 3 = 4).
/// The pre-spike OvisOCR3 ladder (sampling / no-op 2048 grid / column
/// split), still serving the CUDA backend: the o3-degeneration-escape
/// spike's CUDA full-corpus measurement (spike-assets/
/// o3-escape-spike-s4cuda-record.json, corrected 2026-12-10) is
/// net-POSITIVE on CUDA (Overall +0.6204 vs the o3-cuda-tr same-backend
/// baseline, TEDS +1.89pt, zero CDM giveback), but the CUDA enablement
/// gate set (plan §4: G0'/G1/G2/G3/G4 on CUDA itself) has not been
/// executed — the restriction rests on gate incompleteness (plan review
/// BLOCK-4 fix option b), NOT on any quality regression. Flip this face
/// to OVISOCR3_DEGENERATION_RETRY_LADDER once the CUDA gates pass.
pub const OVISOCR3_CUDA_DEGENERATION_RETRY_LADDER: &[DegenerationRetryStep] = &[
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: None,
        sampling: Some(RetrySampling {
            repeat_penalty_milli: 1_200,
            penalty_window: 64,
        }),
        column_split: false,
        render_budget: None,
    },
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: Some(2048),
        sampling: None,
        column_split: false,
        render_budget: None,
    },
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: None,
        sampling: None,
        column_split: true,
        render_budget: None,
    },
];

/// The PaddleOCR-VL ladder (2026-12-11): ONE sampling rung, then the
/// table-routing degeneration fallback takes over. The full-set v3 evidence
/// showed the generic 4-rung ladder rescued ZERO of the 100 degenerated
/// pages (table-dense/newspaper loops survive every grid/render/column
/// perturbation — the failure shape is content-driven, not decode-shape
/// driven), while the frozen penalty profile rescues at the REGION level
/// (v3 per-region retry) and the v4 fallback rebuilds those pages from
/// regions wholesale. Keeping one cheap rung preserves a whole-page second
/// chance; the 3 grid/render/split rungs only burned 30-60 s per dead page.
pub const PADDLEOCRVL_DEGENERATION_RETRY_LADDER: &[DegenerationRetryStep] =
    &[DegenerationRetryStep {
        perturbed: None,
        image_tokens: None,
        sampling: Some(RetrySampling {
            repeat_penalty_milli: 1_200,
            penalty_window: 64,
        }),
        column_split: false,
        render_budget: None,
    }];

pub const OVISOCR3_DEGENERATION_RETRY_LADDER: &[DegenerationRetryStep] = &[
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: None,
        sampling: Some(RetrySampling {
            repeat_penalty_milli: 1_200,
            penalty_window: 64,
        }),
        column_split: false,
        render_budget: None,
    },
    DegenerationRetryStep::perturbed(1, 2),
    DegenerationRetryStep {
        perturbed: None,
        image_tokens: None,
        sampling: None,
        column_split: true,
        render_budget: None,
    },
];

/// The degeneration ladder for one ADAPTER (option-a mitigation; D-6
/// adapter-keyed derivation): the ovisocr3 adapter runs the sampling-first
/// order; paddleocr-vl runs the single sampling rung (its degeneration
/// rescue lives in the table-routing fallback, see
/// [`PADDLEOCRVL_DEGENERATION_RETRY_LADDER`]); every other adapter (and an
/// unregistered one) runs the frozen ladder unchanged. User models inherit
/// the ladder of their DECLARED adapter (custom-model requirement §9.1).
#[must_use]
pub fn ladder_for_adapter(adapter: &AdapterId) -> &'static [DegenerationRetryStep] {
    match adapter.as_str() {
        "ovisocr3" => OVISOCR3_DEGENERATION_RETRY_LADDER,
        "paddleocr-vl" => PADDLEOCRVL_DEGENERATION_RETRY_LADDER,
        _ => DEGENERATION_RETRY_LADDER,
    }
}

/// Backend-keyed ladder selection. Enablement history: the ratio rung was
/// first restricted to vulkan/metal/cpu (plan review BLOCK-4 option b);
/// the CUDA enablement gate set (G0'/G1/G2/G3/G4) then PASSED 2026-12-10
/// (spike-assets/o3-escape-spike-cuda-enablement-evaluation.json — the
/// ungated CUDA full-corpus measurement was net-positive +0.6204, TEDS
/// +1.89pt, zero CDM giveback), so CUDA now receives the same ratio rung
/// as every other backend. The function remains the single switch point
/// for any future per-backend ladder tuning.
#[must_use]
pub fn ladder_for_adapter_on_device(
    adapter: &AdapterId,
    backend: &str,
) -> &'static [DegenerationRetryStep] {
    // 2026-12-10: the CUDA restriction was lifted — enablement gates passed
    // (record: o3-escape-spike-cuda-enablement-evaluation.json). The backend
    // parameter stays as the switch point for any future per-backend tuning.
    let _ = backend;
    ladder_for_adapter(adapter)
}

#[cfg(test)]
mod ovisocr3_ladder_tests {
    use super::*;
    use ocrx_inference_api::{GenerationParams, ImageInput, SUPPORTED_IMAGE_TOKEN_GRIDS};

    #[test]
    fn ladder_order_is_per_model_with_frozen_ovisocr2_fallback() {
        // Option-a mitigation: ovisocr3 moves the sampling rung FIRST —
        // its known failure mode (deterministic blank greedy output on
        // dense pages) is recovered by the sampling chain, and the 2048
        // grid rung is a no-op there (the base budget is already 2048).
        // OvisOCR2 keeps the frozen order byte-identically; unknown models
        // fall back to the frozen ladder (safe default).
        let ovisocr2 = crate::ladder_for_adapter(&AdapterId::new("ovisocr2").unwrap());
        assert_eq!(ovisocr2[0].image_tokens, Some(2048));
        assert!(ovisocr2[0].sampling.is_none());
        assert_eq!(
            ovisocr2[1].sampling,
            Some(RetrySampling {
                repeat_penalty_milli: 1_200,
                penalty_window: 64,
            })
        );
        // B-M2.1/D-17: the M2 rung 2048@4096² sits after penalty, before
        // the column split — and the walk-wide contract budgets every rung.
        assert_eq!(ovisocr2[2].render_budget, Some((4096, 4096)));
        assert_eq!(ovisocr2[2].image_tokens, Some(2048));
        assert!(ovisocr2[3].column_split);
        let ovisocr3 = crate::ladder_for_adapter(&AdapterId::new("ovisocr3").unwrap());
        assert_eq!(
            ovisocr3[0].sampling,
            Some(RetrySampling {
                repeat_penalty_milli: 1_200,
                penalty_window: 64,
            })
        );
        assert_eq!(ovisocr3[1].perturbed, Some((1, 2)));
        assert!(ovisocr3[2].column_split);
        // The ovisocr3 option-a ladder keeps its own 3-rung composition;
        // ovisocr2 carries the adjudicated M2 rung (4 rungs).
        assert_eq!(ovisocr3.len(), 3);
        assert_eq!(ovisocr2.len(), 4);
        // paddleocr-vl: one sampling rung — its rescue lives in the
        // table-routing degeneration fallback, not grid/render rungs.
        let paddle = crate::ladder_for_adapter(&AdapterId::new("paddleocr-vl").unwrap());
        assert_eq!(paddle.len(), 1);
        assert_eq!(
            paddle[0].sampling,
            Some(RetrySampling {
                repeat_penalty_milli: 1_200,
                penalty_window: 64,
            })
        );
        assert!(paddle[0].image_tokens.is_none() && paddle[0].render_budget.is_none());
        assert!(!paddle[0].column_split);
        let unknown = crate::ladder_for_adapter(&AdapterId::new("qwen3-vl").unwrap());
        assert_eq!(unknown.as_ptr(), ovisocr2.as_ptr());
    }

    #[test]
    fn cuda_backend_keeps_the_pre_spike_ladder() {
        // BLOCK-4 fix option b (backend-restricted enablement): the CUDA
        // product face keeps the pre-spike rung set — its enablement gate
        // set (plan §4) has not been executed on CUDA yet (the ungated
        // measurement is net-POSITIVE +0.6204; restriction is on gate
        // incompleteness, not regression) — while vulkan/metal/cpu keep
        // the new ladder. Attempt counts stay equal (both are 3-rung
        // ladders).
        let adapter = AdapterId::new("ovisocr3").unwrap();
        // 2026-12-10 enablement: CUDA now selects the SAME ratio ladder as
        // every other backend (gates passed — see the enablement record).
        // Content asserts pin the rung-2 ratio perturbation on cuda.
        let cuda = crate::ladder_for_adapter_on_device(&adapter, "cuda");
        let vulkan = crate::ladder_for_adapter_on_device(&adapter, "vulkan");
        assert_eq!(cuda, vulkan, "post-enablement cuda matches the new ladder");
        assert_eq!(cuda.len(), 3);
        assert_eq!(cuda[1].perturbed, Some((1, 2)));
    }

    #[test]
    fn the_frozen_ladder_composition_is_model_agnostic() {
        // C8/O3-T18 (D-5 zero-change): the 2048 grid rung, the 1200-milli
        // repeat-penalty rung (window 64), and the column-split rung stay
        // exactly as frozen — the same ladder serves both registered models.
        assert_eq!(DEGENERATION_RETRY_LADDER.len(), 4);
        assert_eq!(DEGENERATION_RETRY_LADDER[0].image_tokens, Some(2048));
        assert_eq!(DEGENERATION_RETRY_LADDER[0].sampling, None);
        assert_eq!(
            DEGENERATION_RETRY_LADDER[1].sampling,
            Some(RetrySampling {
                repeat_penalty_milli: 1_200,
                penalty_window: 64,
            })
        );
        // [2] is the M2 rung (2048@4096²); the column split closes the
        // walk at [3].
        assert_eq!(
            DEGENERATION_RETRY_LADDER[2].render_budget,
            Some((4096, 4096))
        );
        assert!(DEGENERATION_RETRY_LADDER[3].column_split);
        assert_eq!(ATTEMPTS_MAX, 5);
        // The grid contract keeps its single frozen rung.
        assert_eq!(SUPPORTED_IMAGE_TOKEN_GRIDS, &[2048]);
    }

    #[test]
    fn ovisocr3_requests_ride_the_frozen_grid_and_sampling_contract() {
        // The OvisOCR3 request path accepts the frozen 2048 rung (spike:
        // accepted and effective) and rejects non-contract grids through the
        // same validation the ovisocr2 path uses.
        let request = ocrx_inference_api::TaskRequest::new(
            "ovisocr3 probe",
            vec![ImageInput::new("img", 1, 1, vec![1, 2, 3]).unwrap()],
            GenerationParams {
                max_output_tokens: 16,
                temperature_milli: 0,
                thinking: false,
            },
        )
        .unwrap();
        let rung = request
            .clone()
            .with_image_tokens_override(2048)
            .expect("2048 is the frozen grid rung for both models");
        assert_eq!(rung.image_tokens_override, Some(2048));
        assert!(request.clone().with_image_tokens_override(1024).is_err());
        let rung =
            request.with_retry_sampling(RetrySampling::new(1_200, 64).expect("frozen sampling"));
        assert_eq!(
            rung.retry_sampling
                .map(|sampling| sampling.repeat_penalty_milli),
            Some(1_200)
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageStatus {
    Pending,
    Processing,
    Completed,
    Failed,
    Truncated,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageLifecycle {
    pub page_number: u32,
    pub status: PageStatus,
}

impl PageLifecycle {
    /// Creates a pending lifecycle entry.
    ///
    /// # Errors
    ///
    /// [`io::Error`] for a zero page number.
    pub fn new(page_number: u32) -> io::Result<Self> {
        if page_number == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page number must be positive",
            ));
        }
        Ok(Self {
            page_number,
            status: PageStatus::Pending,
        })
    }

    /// Applies one state transition.
    ///
    /// # Errors
    ///
    /// [`io::Error`] for an invalid transition.
    pub fn transition(&mut self, next: PageStatus) -> io::Result<()> {
        let valid = matches!(
            (self.status, next),
            (PageStatus::Pending, PageStatus::Processing)
                | (PageStatus::Processing, PageStatus::Completed)
                | (PageStatus::Processing, PageStatus::Failed)
                | (PageStatus::Processing, PageStatus::Truncated)
                | (PageStatus::Processing, PageStatus::Cancelled)
        );
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid page state transition",
            ));
        }
        self.status = next;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub selected_pages: u32,
    pub completed_pages: u32,
    pub failed_pages: u32,
    pub truncated_pages: u32,
    pub degenerated_pages: u32,
    /// Think removals summed over all committed/skipped pages (Q3.1).
    pub think_blocks_stripped: u64,
    /// R2.6: reread counters summed over committed pages (result.json
    /// `tables_reread_total` / `replaced_total`).
    pub tables_reread_total: u64,
    pub replaced_total: u64,
    /// M4.2/D-63 BLOCK-3: the verified structure-engine identity (serialized
    /// StructureRereadIdentity), populated by the app when the
    /// `--table-structure-reread` arm ran. Empty = the arm did not run
    /// (result.json keeps its exact pre-M4.2 shape).
    pub structure_reread_json: String,
    pub warnings: Vec<String>,
    pub diagnostics: Vec<PageDiagnostic>,
    pub cancelled: bool,
}

#[must_use]
pub fn merge_job_summaries(native: JobSummary, ocr: JobSummary) -> JobSummary {
    let mut warnings = native.warnings;
    warnings.extend(ocr.warnings);
    let mut diagnostics = native.diagnostics;
    diagnostics.extend(ocr.diagnostics);
    JobSummary {
        selected_pages: native.selected_pages.max(ocr.selected_pages),
        completed_pages: native.completed_pages + ocr.completed_pages,
        failed_pages: native.failed_pages + ocr.failed_pages,
        tables_reread_total: native.tables_reread_total + ocr.tables_reread_total,
        replaced_total: native.replaced_total + ocr.replaced_total,
        structure_reread_json: if ocr.structure_reread_json.is_empty() {
            native.structure_reread_json.clone()
        } else {
            ocr.structure_reread_json.clone()
        },
        truncated_pages: native.truncated_pages + ocr.truncated_pages,
        degenerated_pages: native.degenerated_pages + ocr.degenerated_pages,
        think_blocks_stripped: native.think_blocks_stripped + ocr.think_blocks_stripped,
        warnings,
        diagnostics,
        cancelled: native.cancelled || ocr.cancelled,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressSnapshot {
    pub completed: u32,
    pub total: u32,
    pub elapsed_seconds: u64,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    interval_seconds: u64,
    last_emit: Option<u64>,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            interval_seconds: 1,
            last_emit: None,
        }
    }
}

/// Cooperative scan controller: page lifecycles, shared cancellation, and
/// the heartbeat cadence. It owns no model, no renderer, and no I/O.
#[derive(Debug)]
pub struct ScanController {
    pages: Vec<PageLifecycle>,
    cancellation: CancellationToken,
    heartbeat: Heartbeat,
}

impl ScanController {
    /// Builds a controller over the selected pages.
    ///
    /// # Errors
    ///
    /// [`io::Error`] when any page number is zero.
    pub fn new(page_numbers: &[u32]) -> io::Result<Self> {
        let mut pages = Vec::with_capacity(page_numbers.len());
        for page in page_numbers {
            pages.push(PageLifecycle::new(*page)?);
        }
        Ok(Self {
            pages,
            cancellation: CancellationToken::new(),
            heartbeat: Heartbeat::default(),
        })
    }

    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    #[must_use]
    pub fn pages(&self) -> &[PageLifecycle] {
        &self.pages
    }

    /// Applies one transition to a page.
    ///
    /// # Errors
    ///
    /// [`io::Error`] for unknown pages or invalid transitions.
    pub fn transition(&mut self, page: u32, next: PageStatus) -> io::Result<()> {
        let lifecycle = self
            .pages
            .iter_mut()
            .find(|lifecycle| lifecycle.page_number == page)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown page"))?;
        lifecycle.transition(next)
    }

    /// Emits a heartbeat when the interval elapsed (progress contract).
    #[must_use]
    pub fn heartbeat(&mut self, snapshot: ProgressSnapshot) -> Option<ProgressSnapshot> {
        let elapsed = snapshot.elapsed_seconds;
        let due = self
            .heartbeat
            .last_emit
            .is_none_or(|last| elapsed.saturating_sub(last) >= self.heartbeat.interval_seconds);
        if due {
            self.heartbeat.last_emit = Some(elapsed);
            Some(snapshot)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPage {
    pub width: u32,
    pub height: u32,
    pub rgb8: Vec<u8>,
    pub audit: RenderAudit,

    /// Scan-local monotonic render generation: the commit path fetches the
    /// PNG bytes encoded for THIS render, so a degenerated retry's bytes
    /// can never be the first attempt's (phase-4 W3 semantics).
    pub generation: u64,
}

impl RenderedPage {
    /// Validates and builds a rendered page.
    ///
    /// # Errors
    ///
    /// [`io::Error`] for zero dimensions or an RGB8 length mismatch.
    pub fn new(width: u32, height: u32, rgb8: Vec<u8>) -> io::Result<Self> {
        if width == 0 || height == 0 || rgb8.len() != width as usize * height as usize * 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid RGB8 page",
            ));
        }
        Ok(Self {
            width,
            height,
            rgb8,
            generation: 0,
            audit: RenderAudit {
                original_width: width,
                original_height: height,
                rendered_width: width,
                rendered_height: height,
                model_width: width,
                model_height: height,
                scaled: false,
                scale_ratio_numerator: 1,
                scale_ratio_denominator: 1,
            },
        })
    }

    #[must_use]
    pub fn with_audit(mut self, audit: RenderAudit) -> Self {
        self.audit = audit;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageArtifactResult {
    /// The production recognizer does not encode: the PNG comes from the
    /// encode pipeline (overlapped with the window decode). `None` is the
    /// production shape; `Some` keeps fakes and pipeline-less callers
    /// working (inline fallback at commit).
    pub png: Option<Vec<u8>>,
    pub markdown: String,
    pub page_json: String,
    pub truncated: bool,
    pub degenerated: bool,
    pub warnings: Vec<String>,
    /// Think removals at the adapter artifact entry (Q3.1).
    pub think_blocks_stripped: u32,
    /// Pre-crop normalized raw output for the `page-NNNN.raw` sidecar.
    pub raw_output: String,
    /// R2.6 golden-gate counters: tables decoded by the reread pipeline and
    /// tables actually replaced on this page (0 when the pipeline is off).
    pub reread_tables: usize,
    pub reread_replaced: usize,
    /// BLK-6 (review 2026-11-18): per-table reread outcomes serialized
    /// (`RereadTableOutcome[]`); empty when the pipeline is off/skipped.
    /// commit_terminal persists it as `page-NNNN.reread.json` so the B2
    /// adjudicator can attribute multi-table pages per ordinal.
    pub reread_detail_json: String,
    /// M4.3 P2b-3 (D-71): the PRE-reread trigger qualification summary —
    /// `{"qualified":bool,"arm":"whole"|"partial"|"none","base_block_n":u32,
    /// "shape":"..."}`. Persisted as `page-NNNN.trigger.json` so the resume
    /// state machine can classify availability flips WITHOUT inferring from
    /// post-rescue products. Empty when the structure arm is disarmed.
    pub trigger_state_json: String,
    /// Region-native page pipeline (plan P1-4): the page's region audit
    /// (class, box, crop, kind, finish reason, output tokens, retries per
    /// region), persisted as `page-NNNN.region-audit.json` at commit. Empty
    /// on the whole-page path; an empty value on a region-native page
    /// removes a stale audit of an earlier run.
    pub regions_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrQueuePage {
    pub page: u32,
    pub fallback_reason: Option<String>,
}

/// Merges initial OCR plans and native-validation fallbacks deterministically.
#[must_use]
pub fn merge_ocr_queue(initial: &[OcrQueuePage], fallback: &[OcrQueuePage]) -> Vec<OcrQueuePage> {
    let mut merged = initial.to_vec();
    for candidate in fallback {
        if let Some(existing) = merged.iter_mut().find(|page| page.page == candidate.page) {
            if existing.fallback_reason.is_none() {
                existing
                    .fallback_reason
                    .clone_from(&candidate.fallback_reason);
            }
        } else {
            merged.push(candidate.clone());
        }
    }
    merged.sort_by_key(|page| page.page);
    merged
}

#[must_use]
pub fn native_fallback_queue(candidates: &[(u32, Result<(), String>)]) -> Vec<OcrQueuePage> {
    let mut queue: Vec<_> = candidates
        .iter()
        .filter_map(|(page, result)| {
            result.as_ref().err().map(|reason| OcrQueuePage {
                page: *page,
                fallback_reason: Some(reason.clone()),
            })
        })
        .collect();
    queue.sort_by_key(|page| page.page);
    queue.dedup_by_key(|page| page.page);
    queue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_ladder_has_four_rungs_in_the_q14a_m2_order() {
        assert_eq!(DEGENERATION_RETRY_LADDER.len(), 4);
        assert_eq!(ATTEMPTS_MAX, 5);
        // Rung 1: 2048 grid — the walk-wide budget (B-M2.3) starts here.
        assert_eq!(DEGENERATION_RETRY_LADDER[0].image_tokens, Some(2048));
        assert!(DEGENERATION_RETRY_LADDER[0].sampling.is_none());
        assert_eq!(
            DEGENERATION_RETRY_LADDER[0].render_budget,
            Some((4096, 4096))
        );
        // Rung 2: penalty 1200 milli / window 64 — walk-wide grid + budget
        // on every retry rung (spike-faithful supersampling).
        assert_eq!(
            DEGENERATION_RETRY_LADDER[1].sampling,
            Some(RetrySampling {
                repeat_penalty_milli: 1_200,
                penalty_window: 64,
            })
        );
        assert_eq!(DEGENERATION_RETRY_LADDER[1].image_tokens, Some(2048));
        assert_eq!(
            DEGENERATION_RETRY_LADDER[1].render_budget,
            Some((4096, 4096))
        );
        // Rung 3 (B-M2.1/D-17): 2048@4096² — the render-budget retry rung,
        // after penalty, before the column split.
        assert_eq!(DEGENERATION_RETRY_LADDER[2].image_tokens, Some(2048));
        assert!(DEGENERATION_RETRY_LADDER[2].sampling.is_none());
        assert_eq!(
            DEGENERATION_RETRY_LADDER[2].render_budget,
            Some((4096, 4096))
        );
        assert!(!DEGENERATION_RETRY_LADDER[2].column_split);
        // Rung 4: column split, final position only, walk-wide grid+budget.
        assert!(DEGENERATION_RETRY_LADDER[3].column_split);
        assert_eq!(DEGENERATION_RETRY_LADDER[3].image_tokens, Some(2048));
        assert_eq!(
            DEGENERATION_RETRY_LADDER[3].render_budget,
            Some((4096, 4096))
        );
        // No perturbation rungs survive in the frozen table.
        assert!(
            DEGENERATION_RETRY_LADDER
                .iter()
                .all(|rung| rung.perturbed.is_none())
        );
    }

    #[test]
    fn lifecycle_transitions_follow_the_state_machine() {
        let mut page = PageLifecycle::new(1).unwrap();
        assert!(PageLifecycle::new(0).is_err());
        assert!(page.transition(PageStatus::Completed).is_err());
        page.transition(PageStatus::Processing).unwrap();
        page.transition(PageStatus::Truncated).unwrap();
        assert!(page.transition(PageStatus::Completed).is_err());
    }

    #[test]
    fn queue_merges_are_sorted_deduplicated_and_keep_first_reasons() {
        let initial = vec![
            OcrQueuePage {
                page: 3,
                fallback_reason: None,
            },
            OcrQueuePage {
                page: 1,
                fallback_reason: None,
            },
        ];
        let fallback = vec![
            OcrQueuePage {
                page: 2,
                fallback_reason: Some("low coverage".to_owned()),
            },
            OcrQueuePage {
                page: 3,
                fallback_reason: Some("late reason".to_owned()),
            },
        ];
        let merged = merge_ocr_queue(&initial, &fallback);
        let pages: Vec<u32> = merged.iter().map(|page| page.page).collect();
        assert_eq!(pages, [1, 2, 3]);
        // A None initial reason is filled by the fallback's reason (the
        // legacy merge semantics: fallbacks complete, never override).
        assert_eq!(merged[2].fallback_reason.as_deref(), Some("late reason"));
        // Fallback-only entries carry their reason.
        assert_eq!(merged[1].fallback_reason.as_deref(), Some("low coverage"));

        let candidates = vec![(5, Err("no text".to_owned())), (5, Ok(())), (4, Ok(()))];
        let queue = native_fallback_queue(&candidates);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].page, 5);
    }

    #[test]
    fn controller_gates_transitions_and_heartbeats() {
        let mut controller = ScanController::new(&[1, 2]).unwrap();
        assert!(controller.transition(3, PageStatus::Processing).is_err());
        controller.transition(1, PageStatus::Processing).unwrap();
        assert_eq!(controller.pages()[0].status, PageStatus::Processing);
        // First heartbeat always emits; a same-second one does not.
        let snapshot = ProgressSnapshot {
            completed: 1,
            total: 2,
            elapsed_seconds: 5,
            eta_seconds: Some(5),
        };
        assert!(controller.heartbeat(snapshot).is_some());
        assert!(
            controller
                .heartbeat(ProgressSnapshot {
                    elapsed_seconds: 5,
                    ..snapshot
                })
                .is_none()
        );
        assert!(
            controller
                .heartbeat(ProgressSnapshot {
                    elapsed_seconds: 6,
                    ..snapshot
                })
                .is_some()
        );
    }

    #[test]
    fn rendered_page_validates_rgb8_and_carries_the_audit() {
        assert!(RenderedPage::new(2, 2, vec![0; 3]).is_err());
        let page = RenderedPage::new(2, 2, vec![0; 12]).unwrap();
        assert_eq!(page.generation, 0);
        assert_eq!(page.audit.scale_ratio_numerator, 1);
        let audit = page.audit;
        let audited = page.with_audit(RenderAudit {
            original_width: 100,
            ..audit
        });
        assert_eq!(audited.audit.original_width, 100);
        assert!(
            audited
                .audit
                .as_checkpoint_fragment()
                .starts_with("original=100x")
        );
    }

    #[test]
    fn job_summary_merge_adds_counts_and_unions_warnings() {
        let native = JobSummary {
            selected_pages: 2,
            completed_pages: 2,
            failed_pages: 0,
            truncated_pages: 0,
            degenerated_pages: 0,
            think_blocks_stripped: 3,
            tables_reread_total: 0,
            replaced_total: 0,
            structure_reread_json: String::new(),
            warnings: vec!["a".to_owned()],
            diagnostics: vec![],
            cancelled: false,
        };
        let ocr = JobSummary {
            selected_pages: 3,
            completed_pages: 1,
            failed_pages: 1,
            truncated_pages: 1,
            degenerated_pages: 1,
            think_blocks_stripped: 5,
            tables_reread_total: 0,
            replaced_total: 0,
            structure_reread_json: String::new(),
            warnings: vec!["b".to_owned()],
            diagnostics: vec![],
            cancelled: true,
        };
        let merged = merge_job_summaries(native, ocr);
        assert_eq!(merged.selected_pages, 3);
        assert_eq!(merged.completed_pages, 3);
        assert_eq!(merged.failed_pages, 1);
        assert_eq!(merged.truncated_pages, 1);
        assert_eq!(merged.degenerated_pages, 1);
        assert_eq!(merged.think_blocks_stripped, 8);
        assert_eq!(merged.warnings, vec!["a", "b"]);
        assert!(merged.cancelled);
    }
}
