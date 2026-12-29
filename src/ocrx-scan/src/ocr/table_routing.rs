//! Table/formula/title routing gate for the PaddleOCR-VL adapter (route-B
//! layout → region → task-tag routing), pipeline v2.
//!
//! The gate is split around the full-page decode (v2 surgery):
//!
//! **Pre-decode** ([`plan_page_routing`], post-render): the route-B layout
//! detector finds `table` / `display_formula` / `doc_title` /
//! `paragraph_title` regions; each region is cropped from the ORIGINAL
//! pixels into the [`PageRoutingPlan`]; table AND display-formula boxes are
//! white-outed in the page bitmap so the full-page decode stops
//! transcribing them as garbled inline prose (that prose was the routed
//! pages' text/reading-order pollution; the model emits `\(...\)` for
//! everything, so its own output has no `$$` display blocks to fix up).
//!
//! **Post-decode** ([`apply_routing_plan`]): planned tables decode through
//! the frozen `Table Recognition:` task tag (cell-token→HTML), formulas
//! through `Formula Recognition:` (LaTeX), titles through the plain `OCR:`
//! tag (a few tokens each) — and the outputs are assembled IN PLACE:
//! tables and `$$…$$` formula blocks splice at their bbox-derived reading
//! positions between markdown blocks, titles gain a `#`/`##` prefix on
//! their normalized match. Tables and formulas retry once through the
//! frozen sampling chain when the decode degenerated (repetition loop or
//! empty/structure-less output).
//!
//! Pages without detected regions produce an empty plan: no white-out, no
//! extra VLM calls, byte-identical markdown (the v1 off-path contract).

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::ocr::prompt::DEFAULT_MAX_OUTPUT_TOKENS;
use crate::reread::crop_region;
use crate::state::{PageArtifactResult, RenderedPage};
use ocrx_inference_api::{FinishReason, GenerationParams, ImageInput, RetrySampling, TaskRequest};
use ocrx_primitives::CancellationToken;

/// The frozen `Table Recognition:` task-tag prompt (chat-template
/// scaffolding identical to the main pack; the tag selects the table
/// structure output format — cell tokens, not prose).
pub const TABLE_RECOGNITION_V1: &str = "User: Table Recognition:\nAssistant:\n";

/// The frozen `Formula Recognition:` task-tag prompt (isolated display
/// formulas decode to LaTeX).
pub const FORMULA_RECOGNITION_V1: &str = "User: Formula Recognition:\nAssistant:\n";

/// The frozen plain `OCR:` task tag for title crops (a few tokens each —
/// the tag scaffolding is functionally required, spike 2026-12-08).
pub const TITLE_OCR_V1: &str = "User: OCR:\nAssistant:\n";

/// Focused table-crop instruction for tag-less VLMs: the whole-page
/// prompt's "Format tables as HTML" line alone under-performed on crops
/// (the model drifted to markdown/prose tables, which TEDS punishes) —
/// an isolated table task restores the HTML contract.
pub const OVIS_TABLE_CROP_V1: &str = "Recognize the table in the image and output it as a single complete HTML <table> element. Preserve the cell text exactly as written; do not translate, summarize, or add commentary.";

/// Per-adapter prompt set + table decoding mode for the region rescue.
/// paddleocr-vl decodes table crops through its cell-token task tag and
/// converts to HTML; ovisocr3 has no task tags — table crops decode as
/// raw text blocks through the adapter's whole-page prompt.
#[derive(Debug, Clone, Copy)]
pub struct RegionPrompts {
    pub table: &'static str,
    pub formula: &'static str,
    pub text: &'static str,
    pub table_is_cell_tokens: bool,
}

impl RegionPrompts {
    #[must_use]
    pub fn paddle() -> Self {
        Self {
            table: TABLE_RECOGNITION_V1,
            formula: FORMULA_RECOGNITION_V1,
            text: TITLE_OCR_V1,
            table_is_cell_tokens: true,
        }
    }

    /// ovisocr3 (and any tag-less VLM): every region rides the adapter's
    /// whole-page prompt; table crops come back as text blocks.
    #[must_use]
    pub fn tagless(prompt: &'static str) -> Self {
        Self {
            table: OVIS_TABLE_CROP_V1,
            formula: prompt,
            text: prompt,
            table_is_cell_tokens: false,
        }
    }

    /// The decoded table crop body: paddle converts cell tokens to HTML,
    /// tag-less adapters emit the trimmed text block verbatim.
    #[must_use]
    pub fn table_body(&self, raw: &str) -> Option<String> {
        if self.table_is_cell_tokens {
            let html = ocrx_paddleocrvl::html::cell_tokens_to_html(raw);
            (!html.is_empty()).then_some(html)
        } else {
            let text = raw.trim();
            if text.is_empty() {
                return None;
            }
            // The crop answer may wrap the table in prose or code fences —
            // TEDS wants the <table> element alone when one is present.
            if let Some(start) = text.find("<table") {
                if let Some(end) = text.rfind("</table>") {
                    let end = end + "</table>".len();
                    if start < end {
                        return Some(text[start..end].to_owned());
                    }
                }
            }
            Some(text.to_owned())
        }
    }
}

/// The Rust-native SLANet-plus table channel for tag-less adapters: one
/// structure session + one rec session, loaded per document when
/// `OCRX_TABLE_STRUCTURE_MODEL` is set.
pub struct SlanetTableEngine {
    structure: ocrx_table_structure::StructureModel,
    rec: ocrx_table_structure::rec::RecModel,
}

impl SlanetTableEngine {
    /// Loads both sessions from the env-pinned asset paths. No-op for
    /// adapters with task tags.
    ///
    /// # Errors
    ///
    /// Asset path failures propagate from the crate loaders.
    pub fn load_from_env() -> std::io::Result<Option<Self>> {
        let Ok(onnx) = std::env::var("OCRX_TABLE_STRUCTURE_MODEL") else {
            return Ok(None);
        };
        let Ok(rec_onnx) = std::env::var("OCRX_TABLE_REC_MODEL") else {
            return Ok(None);
        };
        let Ok(rec_keys) = std::env::var("OCRX_TABLE_REC_KEYS") else {
            return Ok(None);
        };
        let structure = ocrx_table_structure::StructureModel::load(&PathBuf::from(onnx))
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let rec =
            ocrx_table_structure::rec::RecModel::load(&ocrx_table_structure::rec::RecAssets {
                onnx: PathBuf::from(rec_onnx),
                keys: PathBuf::from(rec_keys),
            })
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(Some(Self { structure, rec }))
    }

    /// Decodes one table crop into assembled HTML.
    ///
    /// # Errors
    ///
    /// Inference failures propagate as I/O errors.
    pub fn decode_table_crop(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> std::io::Result<String> {
        let decode = self
            .structure
            .recognize(width, height, rgb8)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut decode = decode;
        decode
            .fill_cells(width, height, rgb8, &mut self.rec)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(decode.assemble_html())
    }
}

/// Prompt identity for the checkpoint compatibility record.
pub const TABLE_ROUTING_PROMPT_ID: &str = "table-recognition";
pub const TABLE_ROUTING_PROMPT_VERSION: &str = "table-recognition-v1";

/// The frozen plain `OCR:` task tag for text-region crops (identical bytes
/// to [`TITLE_OCR_V1`; a distinct name keeps the decode call sites
/// self-describing in warnings and image ids).
pub const REGION_OCR_V1: &str = "User: OCR:\nAssistant:\n";

/// The routing-pipeline behavior version entering the checkpoint
/// compatibility record. v6 = v5 plus the oversized-table guard (see
/// [`OVERSIZED_TABLE_AREA_FRACTION`]): a table box covering ≥40% of the
/// page is left unrouted — white-outing it deletes the body text inside
/// the box and the table decode never restores prose (the exact root
/// cause that NO-GO'd the v2 formula arm).
pub const TABLE_ROUTING_PIPELINE_VERSION: &str = "table-routing-v5";

/// Formula-arm gate. NO-GO on full-set evidence (OmniDocBench v1.6, 1,651
/// pages, official quick_match, 2026-12-11): white-outing display-formula
/// regions collapsed formula CDM 0.8915 -> 0.7528 and dragged reading
/// order −0.051 / text −0.021 (formula-routed pages average reading-edit
/// +0.216 vs the baseline; table-only pages −0.006). Root causes, both
/// structural: (a) the detector under-detects on workbook/inline-dense
/// pages — the whole-page decode's inline rendering carries far more
/// formulas than the found regions, so white-out deletes content the
/// fragments never restore; (b) the whole-page output has NO `$$` blocks
/// at all, so there is no safe pairing anchor and per-page count mismatches
/// break sample pairing. Re-enable only with a fix for both. The decode
/// machinery ([`RoutedRegionDecoder::decode_formula`],
/// `decode_formula_fragments`) stays for that flip.
pub const FORMULA_ROUTING_ENABLED: bool = false;

/// Degeneration-fallback gate. GO on the v3 partial-page evidence
/// (2026-12-11): the 82 still-degenerated full-set pages are 60 newspaper
/// multi-column layouts — whole-page transcription interleaves the columns
/// into garble and loops (the parse-side repetition crop saves the tail but
/// the surviving text stays column-shuffled), and the ladder cannot rescue
/// that shape. The fallback re-decodes the page region-by-region through
/// the task tags and rebuilds the markdown in XY-cut reading order. It
/// fires ONLY where the whole-page decode is already degenerated/truncated,
/// so its blast radius is bounded to pages whose current output is
/// garbage-by-construction.
pub const DEGENERATION_FALLBACK_ENABLED: bool = true;

/// Layout classes the fallback decodes as plain text crops (`OCR:` tag) —
/// indices into [`ocrx_layout::LABELS`]: abstract, algorithm, aside_text,
/// content, figure_title (captions), footnote, reference,
/// reference_content, text. Deliberately excluded: `inline_formula` (the
/// surrounding text crop already carries it inline — a separate decode
/// would duplicate it), `header`/`footer`/`number` (page furniture), and
/// the visually structured classes (`image`, `chart`, `seal`,
/// `header_image`, `footer_image`, `formula_number`).
pub const FALLBACK_TEXT_CLASS_IDS: &[usize] = &[0, 1, 2, 4, 7, 10, 18, 19, 22];

/// A whole-page decode below this many non-whitespace characters is a
/// suspected silent content drop: the model finished cleanly (EOS — no
/// repetition loop, no truncation) but under-generated on a
/// sparse/illustrated page, keeping only headings/fragments. Calibration
/// on the v4 full set (1,651 pages, 2026-12-12): <250 fires 199 pages
/// (12.1%), 185 of them demonstrably GT-recoverable (ovisocr3 text edit
/// < 0.25 on the same page) with ~17 edit mass to win; the blank-page
/// false positives are absorbed by the fallback's own detection pass
/// (no text regions -> no-op) and the thin-mode acceptance guard.
pub const THIN_OUTPUT_CHAR_THRESHOLD: usize = 250;

/// Oversized-table guard gate. NO-GO on the 477-routed-page validation
/// (2026-12-12): skipping the 83 >=40%-area boxes crashed table TEDS
/// 0.8588 -> 0.6969 (-0.162) while text (-0.0002) and reading (-0.0013)
/// did NOT recover — the whole-page decode's transcription of
/// table-heavy pages is too garbled for the returned prose to score. The
/// swallowed-prose class (e.g. the scihub page whose ~58%-area table box
/// deleted its analysis paragraphs) is real but rare and cheaper than
/// the TEDS collateral. Machinery kept for a detector-quality fix.
pub const OVERSIZED_TABLE_GUARD_ENABLED: bool = false;
pub const OVERSIZED_TABLE_AREA_FRACTION: f64 = 0.40;

/// `true` when `bbox` covers at least [`OVERSIZED_TABLE_AREA_FRACTION`] of
/// a `width` × `height` page.
#[must_use]
pub fn is_oversized_table(bbox: &[u32; 4], width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let box_area =
        f64::from(bbox[2].saturating_sub(bbox[0])) * f64::from(bbox[3].saturating_sub(bbox[1]));
    let page_area = f64::from(width) * f64::from(height);
    box_area / page_area >= OVERSIZED_TABLE_AREA_FRACTION
}

/// `true` when the whole-page markdown carries fewer than
/// [`THIN_OUTPUT_CHAR_THRESHOLD`] non-whitespace characters.
#[must_use]
pub fn is_suspiciously_thin(markdown: &str) -> bool {
    markdown.chars().filter(|ch| !ch.is_whitespace()).count() < THIN_OUTPUT_CHAR_THRESHOLD
}

/// Why the fallback fired. `Degenerate` pages are garbage-by-construction
/// (repetition loop / truncation survived the ladder) — the assembly
/// replaces the markdown unconditionally. `ThinOutput` pages produced a
/// clean but tiny decode — the assembly replaces it ONLY when it carries
/// strictly more text (assembling less than the whole-page decode would
/// trade real fragments away).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackMode {
    Degenerate,
    ThinOutput,
}

/// The frozen sampling chain for routed-region degeneration retries (the
/// ovisocr3 ladder's leading sampling rung).
///
/// # Panics
///
/// Never in practice: the frozen constants sit inside the validated range.
#[must_use]
pub fn frozen_retry_sampling() -> RetrySampling {
    RetrySampling::new(1_200, 64).expect("frozen retry sampling validates")
}

/// One detected layout region the gate cares about, in original pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionBox {
    pub class_id: usize,
    pub bbox: [u32; 4],
}

/// The layout side of the gate, abstracted for testability: yields the
/// detector's regions (all classes — the gate filters) in original-page
/// pixels.
pub trait RegionSource {
    /// # Errors
    ///
    /// Implementation-defined (the real detector maps `LayoutError`).
    fn detect_regions(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<Vec<RegionBox>, LayoutIoError>;
}

pub type LayoutIoError = std::io::Error;

/// Routing state carried per document (`RereadArms.table_routing`).
pub struct TableRoutingState {
    pub detector: ocrx_layout::detector::LayoutDetector,
    pub conf: f64,
}

impl RegionSource for TableRoutingState {
    fn detect_regions(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<Vec<RegionBox>, LayoutIoError> {
        let regions = self
            .detector
            .detect(width, height, rgb8, self.conf as f32)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(regions
            .into_iter()
            .map(|region| RegionBox {
                class_id: region.class_id,
                bbox: region.bbox,
            })
            .collect())
    }
}

/// One planned routed region: its page bbox plus the crop decoded AFTER
/// the full-page pass (crops come from the ORIGINAL pixels, taken before
/// the table boxes are white-outed).
#[derive(Debug)]
pub struct PlannedRegion {
    pub bbox: [u32; 4],
    pub crop: RenderedPage,
}

/// One planned title region with its markdown heading level (1 =
/// `doc_title`, 2 = `paragraph_title`).
#[derive(Debug)]
pub struct PlannedTitle {
    pub bbox: [u32; 4],
    pub level: u8,
    pub crop: RenderedPage,
}

/// The per-page routing plan made pre-decode and consumed post-decode. An
/// empty plan = the byte-identical no-routing path.
#[derive(Debug, Default)]
pub struct PageRoutingPlan {
    pub page_width: u32,
    pub page_height: u32,
    pub tables: Vec<PlannedRegion>,
    pub formulas: Vec<PlannedRegion>,
    pub titles: Vec<PlannedTitle>,
    /// Oversized table boxes skipped by the guard (visibility channel).
    pub oversized_tables_skipped: usize,
}

impl PageRoutingPlan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.formulas.is_empty() && self.titles.is_empty()
    }

    /// The boxes white-outed before the full-page decode: tables AND
    /// display formulas (both come back as spliced fragments). Titles stay
    /// — only a `#` prefix is added to the existing line.
    #[must_use]
    pub fn white_out_boxes(&self) -> Vec<[u32; 4]> {
        self.tables
            .iter()
            .chain(self.formulas.iter())
            .map(|region| region.bbox)
            .collect()
    }
}

/// Detects the routed classes on one rendered page and crops each region
/// from the ORIGINAL pixels (call before [`white_out`]).
///
/// # Errors
///
/// Layout failures or degenerate crop regions propagate.
pub fn plan_page_routing<S>(
    source: &mut S,
    page_image: &RenderedPage,
) -> Result<PageRoutingPlan, LayoutIoError>
where
    S: RegionSource + ?Sized,
{
    let regions = source.detect_regions(page_image.width, page_image.height, &page_image.rgb8)?;
    let crop_at = |bbox: &[u32; 4]| -> std::io::Result<RenderedPage> {
        crop_region(
            page_image,
            (
                f64::from(bbox[0]),
                f64::from(bbox[1]),
                f64::from(bbox[2]),
                f64::from(bbox[3]),
            ),
        )
    };
    let mut plan = PageRoutingPlan {
        page_width: page_image.width,
        page_height: page_image.height,
        ..PageRoutingPlan::default()
    };
    let by_class = |class_id: usize| -> Vec<&RegionBox> {
        let mut matched: Vec<&RegionBox> = regions
            .iter()
            .filter(|region| region.class_id == class_id)
            .collect();
        matched.sort_by_key(|region| (region.bbox[1], region.bbox[0]));
        matched
    };
    for region in by_class(ocrx_layout::TABLE_CLASS_ID) {
        // Oversized-table guard: a ≥40%-area box likely swallowed body
        // text; white-outing it deletes prose the table decode never
        // restores. Leave it unrouted (v1 whole-page behavior for the box).
        if OVERSIZED_TABLE_GUARD_ENABLED
            && is_oversized_table(&region.bbox, page_image.width, page_image.height)
        {
            plan.oversized_tables_skipped += 1;
            continue;
        }
        plan.tables.push(PlannedRegion {
            bbox: region.bbox,
            crop: crop_at(&region.bbox)?,
        });
    }
    if FORMULA_ROUTING_ENABLED {
        for region in by_class(ocrx_layout::DISPLAY_FORMULA_CLASS_ID) {
            plan.formulas.push(PlannedRegion {
                bbox: region.bbox,
                crop: crop_at(&region.bbox)?,
            });
        }
    }
    for region in by_class(ocrx_layout::DOC_TITLE_CLASS_ID) {
        plan.titles.push(PlannedTitle {
            bbox: region.bbox,
            level: 1,
            crop: crop_at(&region.bbox)?,
        });
    }
    for region in by_class(ocrx_layout::PARAGRAPH_TITLE_CLASS_ID) {
        plan.titles.push(PlannedTitle {
            bbox: region.bbox,
            level: 2,
            crop: crop_at(&region.bbox)?,
        });
    }
    // Titles assemble in reading order: doc titles first (they head the
    // page), then paragraph titles top-left.
    plan.titles
        .sort_by_key(|title| (title.bbox[1], title.bbox[0]));
    Ok(plan)
}

/// White-outs the given boxes IN PLACE (pure white 255, bounds-clamped).
/// Runs after [`plan_page_routing`] and BEFORE the full-page decode.
///
/// # Panics
///
/// Never in practice: box coordinates are u32, clamped to the bitmap
/// bounds before indexing.
pub fn white_out(page_image: &mut RenderedPage, boxes: &[[u32; 4]]) {
    let width = page_image.width;
    let height = page_image.height;
    for &[x0, y0, x1, y1] in boxes {
        let x0 = (x0.min(x1)).min(width.saturating_sub(1));
        let x1 = (x1.max(x0)).clamp(x0 + 1, width);
        let y0 = (y0.min(y1)).min(height.saturating_sub(1));
        let y1 = (y1.max(y0)).clamp(y0 + 1, height);
        let stride = usize::try_from(width).expect("width fits usize") * 3;
        for row in y0..y1 {
            let base = usize::try_from(row).expect("row fits usize") * stride
                + usize::try_from(x0).expect("col fits usize") * 3;
            let span = usize::try_from(x1 - x0).expect("span fits usize") * 3;
            page_image.rgb8[base..base + span].fill(255);
        }
    }
}

/// XY-cut reading order over region boxes (original-page pixels):
/// recursively splits the page into columns (clean x-gaps), then each
/// column into rows (clean y-gaps), alternating per level — the classic
/// multi-column order a linear (y0, x0) sort cannot produce. The column
/// cut comes first because articles run DOWN a column; a full-width
/// masthead crosses every x gap, blocks the column split, and orders first
/// via the fallback row split. A gap is clean when no box crosses it.
/// Leaves (singletons, depth exhaustion or gapless sets) keep the reading
/// sort (y0, x0). Returns indices into `boxes` in reading order.
#[must_use]
pub fn reading_order_xy_cut(boxes: &[[u32; 4]]) -> Vec<usize> {
    /// The index groups cut by clean gaps along one axis (true = x/columns,
    /// false = y/rows): sweep by interval start, closing a group whenever
    /// the next interval starts past every interval seen so far (a box
    /// crossing the gap keeps `max_end` ahead, so the gap never opens).
    /// `None` = gapless (one group, no cut).
    fn groups_on_axis(
        boxes: &[[u32; 4]],
        indices: &[usize],
        split_by_x: bool,
    ) -> Option<Vec<Vec<usize>>> {
        let axis = |bbox: &[u32; 4]| {
            if split_by_x {
                (bbox[0], bbox[2])
            } else {
                (bbox[1], bbox[3])
            }
        };
        let mut sorted: Vec<usize> = indices.to_vec();
        sorted.sort_by_key(|&index| axis(&boxes[index]).0);
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        let mut max_end = 0_u32;
        for index in sorted {
            let (start, end) = axis(&boxes[index]);
            if !current.is_empty() && start > max_end {
                groups.push(std::mem::take(&mut current));
            }
            current.push(index);
            max_end = max_end.max(end);
        }
        if !current.is_empty() {
            groups.push(current);
        }
        (groups.len() > 1).then_some(groups)
    }

    fn recurse(
        boxes: &[[u32; 4]],
        indices: &[usize],
        split_by_x: bool,
        depth: u32,
        out: &mut Vec<usize>,
    ) {
        if indices.len() <= 1 || depth > 8 {
            out.extend_from_slice(indices);
            return;
        }
        // Prefer the current axis; when it is gapless, try the other one
        // before falling back to the reading sort.
        let groups = groups_on_axis(boxes, indices, split_by_x)
            .or_else(|| groups_on_axis(boxes, indices, !split_by_x));
        match groups {
            Some(groups) => {
                for group in &groups {
                    recurse(boxes, group, !split_by_x, depth + 1, out);
                }
            }
            None => {
                let mut leaf: Vec<usize> = indices.to_vec();
                leaf.sort_by_key(|&index| (boxes[index][1], boxes[index][0]));
                out.extend_from_slice(&leaf);
            }
        }
    }

    let mut out = Vec::with_capacity(boxes.len());
    let indices: Vec<usize> = (0..boxes.len()).collect();
    recurse(boxes, &indices, true, 0, &mut out);
    out
}

/// One routed-region decode outcome: the trimmed text plus whether the
/// frozen sampling retry fired (visibility channel only — the caller's
/// output selection is already final).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDecodeOutput {
    pub raw: String,
    pub retried: bool,
}

/// The session side, abstracted for testability: decodes one planned crop
/// through the VLM under its task tag.
pub trait RoutedRegionDecoder {
    /// Table structure decode (cell tokens). Retries once on a degenerate
    /// decode (repetition loop or HTML-empty output).
    ///
    /// # Errors
    ///
    /// Session/decode failures as I/O errors.
    fn decode_table(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput>;

    /// Display-formula decode (LaTeX). Retries once on a degenerate decode.
    ///
    /// # Errors
    ///
    /// Session/decode failures as I/O errors.
    fn decode_formula(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput>;

    /// Title decode (plain text, a few tokens; no retry channel).
    ///
    /// # Errors
    ///
    /// Session/decode failures as I/O errors.
    fn decode_title(&mut self, ordinal: usize, crop: &RenderedPage) -> std::io::Result<String>;

    /// Plain-text region decode (`OCR:` tag) — the degeneration fallback's
    /// body channel. Retries once on a degenerate decode (repetition loop
    /// or empty output).
    ///
    /// # Errors
    ///
    /// Session/decode failures as I/O errors.
    fn decode_text(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput>;

    /// The adapter's prompt/table decoding mode (drives table-body
    /// conversion at the call sites).
    fn prompts(&self) -> RegionPrompts;
}

/// Real decoder: rides the session exactly like the page recognizer, with
/// the frozen task-tag prompts and the adapter-default token budget.
pub struct SessionRegionDecoder<'s> {
    pub session: &'s mut dyn ocrx_inference_api::InferenceSession,
    pub max_output_tokens: u32,
    pub page: u32,
    pub prompts: RegionPrompts,
    /// Tag-less adapters with the Rust-native table channel: table crops
    /// decode through SLANet-plus + rec instead of the text prompt.
    pub slanet: Option<&'s mut SlanetTableEngine>,
}

impl SessionRegionDecoder<'_> {
    fn image_id(&self, kind: &str, ordinal: usize) -> String {
        format!("page-{}-{kind}-{ordinal}", self.page)
    }

    fn submit_decoded(
        &mut self,
        prompt: &str,
        image_id: String,
        crop: &RenderedPage,
        retry_sampling: Option<RetrySampling>,
    ) -> std::io::Result<ocrx_inference_api::TaskResponse> {
        let generation = GenerationParams {
            max_output_tokens: if self.max_output_tokens == 0 {
                DEFAULT_MAX_OUTPUT_TOKENS
            } else {
                self.max_output_tokens
            },
            temperature_milli: 0,
            thinking: false,
        };
        let image = ImageInput::new(image_id, crop.width, crop.height, crop.rgb8.clone()).map_err(
            |error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()),
        )?;
        let mut request =
            TaskRequest::new(prompt.to_owned(), vec![image], generation).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
            })?;
        if let Some(sampling) = retry_sampling {
            request = request.with_retry_sampling(sampling);
        }
        let cancellation = CancellationToken::new();
        self.session
            .submit(request, &cancellation, &mut |_| {})
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    /// One greedy decode; a degenerate decode (repetition loop or empty
    /// output) retries once through the frozen sampling chain. The retry
    /// result wins when it is non-empty; the greedy result stays the
    /// fallback (best effort — the caller's emptiness channel still sees a
    /// dead region).
    fn decode_with_repetition_retry(
        &mut self,
        prompt: &str,
        image_id: String,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput> {
        let first = self.submit_decoded(prompt, image_id.clone(), crop, None)?;
        let first_raw = first.raw_text.trim().to_owned();
        let degenerate =
            first.finish_reason == FinishReason::RepetitionLoop || first_raw.is_empty();
        if !degenerate {
            return Ok(TaskDecodeOutput {
                raw: first_raw,
                retried: false,
            });
        }
        let second = self.submit_decoded(prompt, image_id, crop, Some(frozen_retry_sampling()))?;
        let second_raw = second.raw_text.trim().to_owned();
        let raw = if second_raw.is_empty() {
            first_raw
        } else {
            second_raw
        };
        Ok(TaskDecodeOutput { raw, retried: true })
    }
}

impl RoutedRegionDecoder for SessionRegionDecoder<'_> {
    fn decode_table(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput> {
        let image_id = self.image_id("table", ordinal);
        if let Some(engine) = self.slanet.as_mut() {
            let html = engine.decode_table_crop(crop.width, crop.height, &crop.rgb8)?;
            return Ok(TaskDecodeOutput {
                raw: html,
                retried: false,
            });
        }
        let first = self.submit_decoded(self.prompts.table, image_id.clone(), crop, None)?;
        let first_raw = first.raw_text.trim().to_owned();
        let degenerate = first.finish_reason == FinishReason::RepetitionLoop
            || self.prompts.table_body(&first_raw).is_none();
        if !degenerate {
            return Ok(TaskDecodeOutput {
                raw: first_raw,
                retried: false,
            });
        }
        let second = self.submit_decoded(
            self.prompts.table,
            image_id,
            crop,
            Some(frozen_retry_sampling()),
        )?;
        let second_raw = second.raw_text.trim().to_owned();
        // The retry wins only when it produced structure; otherwise the
        // greedy output stays the (skipped-channel) fallback.
        let raw = if self.prompts.table_body(&second_raw).is_none() {
            first_raw
        } else {
            second_raw
        };
        Ok(TaskDecodeOutput { raw, retried: true })
    }

    fn decode_formula(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput> {
        let image_id = self.image_id("formula", ordinal);
        self.decode_with_repetition_retry(FORMULA_RECOGNITION_V1, image_id, crop)
    }

    fn decode_title(&mut self, ordinal: usize, crop: &RenderedPage) -> std::io::Result<String> {
        let image_id = self.image_id("title", ordinal);
        let response = self.submit_decoded(self.prompts.text, image_id, crop, None)?;
        Ok(response.raw_text.trim().to_owned())
    }

    fn decode_text(
        &mut self,
        ordinal: usize,
        crop: &RenderedPage,
    ) -> std::io::Result<TaskDecodeOutput> {
        let image_id = self.image_id("text", ordinal);
        self.decode_with_repetition_retry(self.prompts.text, image_id, crop)
    }

    fn prompts(&self) -> RegionPrompts {
        self.prompts
    }
}

/// Consumes one page's routing plan post-decode: decodes planned regions
/// through their task tags and assembles the outputs IN PLACE. `pages`
/// warnings ride the structured channel (`table_routed:<n>`,
/// `table_routed_skipped:<n>`, `table_routed_retried:<n>`,
/// `formula_routed:<n>`, `formula_routed_skipped:<n>`, `title_routed:<n>`,
/// `title_unmatched:<n>`). An empty plan is a no-op (byte-identical).
///
/// # Errors
///
/// Session failures propagate (the gate layer decides degrade semantics;
/// the default run arms routing best-effort).
pub fn apply_routing_plan<D>(
    page: u32,
    plan: &PageRoutingPlan,
    artifact: &mut PageArtifactResult,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
) -> std::io::Result<()>
where
    D: RoutedRegionDecoder + ?Sized,
{
    if plan.is_empty() {
        return Ok(());
    }
    // Tables and formulas both decode into spliced fragments (HTML /
    // `$$…$$` LaTeX); one splice pass places both classes by reading
    // position. Titles apply after the splice (content-based line match is
    // splice-order independent).
    let mut tables = decode_table_fragments(page, plan, decoder)?;
    let mut formulas = decode_formula_fragments(page, plan, decoder)?;
    let mut fragments = std::mem::take(&mut tables.fragments);
    fragments.append(&mut formulas.fragments);
    if !fragments.is_empty() {
        artifact.markdown =
            splice_tables_at_reading_positions(&artifact.markdown, plan.page_height, &fragments);
    }
    emit_fragment_warnings("table_routed", &tables, warnings);
    emit_fragment_warnings("formula_routed", &formulas, warnings);
    apply_title_headings(plan, artifact, decoder, warnings)?;
    Ok(())
}

/// Degeneration/thin-output fallback (pipeline v5): re-decodes a page the
/// whole-page decode failed on — region-by-region through the task tags —
/// and REPLACES the page markdown with the XY-cut reading-order assembly.
/// Returns `true` when the markdown was replaced (the caller then skips
/// the splice/titles path and the page commits as a clean success instead
/// of partial).
///
/// Region sources: the routed classes reuse the PRE-DECODE plan (their
/// crops are original-pixel — the page bitmap here is already white-outed);
/// the plain-text classes are detected NOW on the white-outed bitmap and
/// cropped from it (their pixels are untouched by the table white-out).
///
/// In [`FallbackMode::ThinOutput`] the replacement is gated: the assembly
/// must carry strictly more non-whitespace text than the whole-page decode
/// it would replace, and a no-region page (genuinely blank) is a no-op.
///
/// # Errors
///
/// Layout failures or session failures propagate (same degrade semantics
/// as the routing gate — the caller keeps the whole-page output path when
/// this returns `false` or errors).
#[allow(clippy::too_many_arguments)]
pub fn try_degeneration_fallback<D, S>(
    page: u32,
    page_image: &RenderedPage,
    plan: &PageRoutingPlan,
    artifact: &mut PageArtifactResult,
    source: &mut S,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
    mode: FallbackMode,
) -> std::io::Result<bool>
where
    S: RegionSource + ?Sized,
    D: RoutedRegionDecoder + ?Sized,
{
    let regions = source.detect_regions(page_image.width, page_image.height, &page_image.rgb8)?;
    let crop_at = |bbox: &[u32; 4]| -> std::io::Result<RenderedPage> {
        crop_region(
            page_image,
            (
                f64::from(bbox[0]),
                f64::from(bbox[1]),
                f64::from(bbox[2]),
                f64::from(bbox[3]),
            ),
        )
    };
    let mut skipped = 0_usize;
    let mut retried = 0_usize;
    let mut blocks: Vec<([u32; 4], String)> = Vec::new();
    // Plain-text classes first (fixed order keeps the session image ids
    // deterministic), then the routed classes from the plan.
    let mut text_regions: Vec<&RegionBox> = regions
        .iter()
        .filter(|region| FALLBACK_TEXT_CLASS_IDS.contains(&region.class_id))
        .collect();
    text_regions.sort_by_key(|region| (region.bbox[1], region.bbox[0]));
    for (ordinal, region) in text_regions.iter().enumerate() {
        let crop = crop_at(&region.bbox)?;
        let output = decoder.decode_text(ordinal, &crop)?;
        if output.retried {
            retried += 1;
        }
        let text = output.raw.trim().to_owned();
        if text.is_empty() {
            skipped += 1;
            continue;
        }
        blocks.push((region.bbox, text));
    }
    for (ordinal, title) in plan.titles.iter().enumerate() {
        let text = decoder.decode_title(ordinal, &title.crop)?;
        let key = normalize_key(&text);
        if key.chars().count() < 3 {
            skipped += 1;
            continue;
        }
        let prefix = if title.level == 1 { "# " } else { "## " };
        blocks.push((title.bbox, format!("{prefix}{}", text.trim())));
    }
    if FORMULA_ROUTING_ENABLED {
        for (ordinal, region) in plan.formulas.iter().enumerate() {
            let output = decoder.decode_formula(ordinal, &region.crop)?;
            let latex = strip_math_delimiters(output.raw.trim());
            if latex.is_empty() {
                skipped += 1;
                continue;
            }
            let block = format!("$$\n{latex}\n$$");
            blocks.push((
                region.bbox,
                format_fragment_marker("ocrx:formula-routing", page, ordinal, region.bbox, &block),
            ));
        }
    }
    for (ordinal, region) in plan.tables.iter().enumerate() {
        let output = decoder.decode_table(ordinal, &region.crop)?;
        if output.retried {
            retried += 1;
        }
        let Some(html) = decoder.prompts().table_body(&output.raw) else {
            skipped += 1;
            continue;
        };
        blocks.push((
            region.bbox,
            format_fragment_marker("ocrx:table-routing", page, ordinal, region.bbox, &html),
        ));
    }
    if blocks.is_empty() {
        return Ok(false);
    }
    let boxes: Vec<[u32; 4]> = blocks.iter().map(|(bbox, _)| *bbox).collect();
    let order = reading_order_xy_cut(&boxes);
    let assembled: String = order
        .iter()
        .map(|&index| blocks[index].1.trim())
        .collect::<Vec<&str>>()
        .join("\n\n")
        + "\n";
    let original = std::mem::take(&mut artifact.markdown);
    let original_nonws = original.chars().filter(|ch| !ch.is_whitespace()).count();
    let assembled_nonws = assembled.chars().filter(|ch| !ch.is_whitespace()).count();
    let thin_mode = mode == FallbackMode::ThinOutput;
    if thin_mode && assembled_nonws <= original_nonws {
        // The region assembly found nothing beyond the whole-page decode —
        // keep the original output (the drop, if any, is content the
        // detector cannot see either).
        artifact.markdown = original;
        return Ok(false);
    }
    artifact.markdown = assembled;
    artifact.degenerated = false;
    artifact.truncated = false;
    let prefix = if thin_mode {
        "thin_output_rescue"
    } else {
        "degeneration_fallback"
    };
    warnings.insert(format!("{prefix}:{}", blocks.len()));
    if skipped > 0 {
        warnings.insert(format!("{prefix}_skipped:{skipped}"));
    }
    if retried > 0 {
        warnings.insert(format!("{prefix}_retried:{retried}"));
    }
    Ok(true)
}

/// One task's decoded splice fragments plus its skip/retry counts. `routed`
/// stays authoritative after `fragments` is moved out for the splice.
struct FragmentBatch {
    fragments: Vec<([u32; 4], String)>,
    routed: usize,
    skipped: usize,
    retried: usize,
}

impl FragmentBatch {
    fn routed_count(&self) -> usize {
        self.routed
    }
}

fn emit_fragment_warnings(prefix: &str, batch: &FragmentBatch, warnings: &mut BTreeSet<String>) {
    if batch.routed_count() > 0 {
        warnings.insert(format!("{}:{}", prefix, batch.routed_count()));
    }
    if batch.skipped > 0 {
        warnings.insert(format!("{}_skipped:{}", prefix, batch.skipped));
    }
    if batch.retried > 0 {
        warnings.insert(format!("{}_retried:{}", prefix, batch.retried));
    }
}

/// v2 table assembly: decode planned tables into HTML splice fragments
/// (v1 appended them at page end).
fn decode_table_fragments<D>(
    page: u32,
    plan: &PageRoutingPlan,
    decoder: &mut D,
) -> std::io::Result<FragmentBatch>
where
    D: RoutedRegionDecoder + ?Sized,
{
    let mut batch = FragmentBatch {
        fragments: Vec::new(),
        routed: 0,
        skipped: 0,
        retried: 0,
    };
    for (ordinal, region) in plan.tables.iter().enumerate() {
        let output = decoder.decode_table(ordinal, &region.crop)?;
        if output.retried {
            batch.retried += 1;
        }
        let Some(html) = decoder.prompts().table_body(&output.raw) else {
            batch.skipped += 1;
            continue;
        };
        batch.routed += 1;
        batch.fragments.push((
            region.bbox,
            format_fragment_marker("ocrx:table-routing", page, ordinal, region.bbox, &html),
        ));
    }
    Ok(batch)
}

/// v2 formula assembly: decode planned display formulas into `$$…$$`
/// splice fragments (the white-out removed the model's inline `\(...\)`
/// rendering of them; the evaluator's display-formula channel is `$$`).
fn decode_formula_fragments<D>(
    page: u32,
    plan: &PageRoutingPlan,
    decoder: &mut D,
) -> std::io::Result<FragmentBatch>
where
    D: RoutedRegionDecoder + ?Sized,
{
    let mut batch = FragmentBatch {
        fragments: Vec::new(),
        routed: 0,
        skipped: 0,
        retried: 0,
    };
    for (ordinal, region) in plan.formulas.iter().enumerate() {
        let output = decoder.decode_formula(ordinal, &region.crop)?;
        if output.retried {
            batch.retried += 1;
        }
        let latex = strip_math_delimiters(output.raw.trim());
        if latex.is_empty() {
            batch.skipped += 1;
            continue;
        }
        batch.routed += 1;
        let block = format!("$$\n{latex}\n$$");
        batch.fragments.push((
            region.bbox,
            format_fragment_marker("ocrx:formula-routing", page, ordinal, region.bbox, &block),
        ));
    }
    Ok(batch)
}

/// Strips one enclosing math-delimiter pair from a decoded formula body
/// (the model still emits `\(…\)` / `\[…\]` / `$…$` wrappers inside an
/// isolated crop's answer; nested inside the spliced `$$…$$` they are
/// redundant and pollute the evaluator's LaTeX comparison).
#[must_use]
pub fn strip_math_delimiters(latex: &str) -> &str {
    let trimmed = latex.trim();
    for (open, close) in [("\\[", "\\]"), ("\\(", "\\)"), ("$$", "$$")] {
        if let Some(rest) = trimmed.strip_prefix(open)
            && let Some(body) = rest.strip_suffix(close)
        {
            return body.trim();
        }
    }
    // Single-dollar wrapper only when no inner dollars remain (otherwise a
    // multi-formula answer would be mangled).
    if let Some(rest) = trimmed.strip_prefix('$')
        && let Some(body) = rest.strip_suffix('$')
        && !body.contains('$')
    {
        return body.trim();
    }
    trimmed
}

fn format_fragment_marker(
    marker: &str,
    page: u32,
    ordinal: usize,
    bbox: [u32; 4],
    body: &str,
) -> String {
    format!(
        "<!-- {marker} page={page} ordinal={ordinal} bbox={x0},{y0},{x1},{y1} -->\n{body}",
        x0 = bbox[0],
        y0 = bbox[1],
        x1 = bbox[2],
        y1 = bbox[3],
    )
}

/// v2 title assembly: decode planned title crops (a few tokens each) and
/// prefix the matching markdown line with its heading level
/// (`doc_title` → `#`, `paragraph_title` → `##`). Normalized containment
/// matching; a title with no markdown line match is silently skipped —
/// the arm can only add structure the page decode already produced.
///
/// # Errors
///
/// Session failures propagate (consistent with the table/formula arms).
fn apply_title_headings<D>(
    plan: &PageRoutingPlan,
    artifact: &mut PageArtifactResult,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
) -> std::io::Result<()>
where
    D: RoutedRegionDecoder + ?Sized,
{
    if plan.titles.is_empty() {
        return Ok(());
    }
    let mut headings: Vec<(u8, String)> = Vec::with_capacity(plan.titles.len());
    let mut unmatched = 0usize;
    for (ordinal, title) in plan.titles.iter().enumerate() {
        let text = decoder.decode_title(ordinal, &title.crop)?;
        let key = normalize_key(&text);
        if key.chars().count() < 3 {
            unmatched += 1;
            continue;
        }
        headings.push((title.level, key));
    }
    let (marked, matched, still_unmatched) = apply_heading_prefixes(&artifact.markdown, &headings);
    artifact.markdown = marked;
    unmatched += still_unmatched;
    if matched > 0 {
        warnings.insert(format!("title_routed:{matched}"));
    }
    if unmatched > 0 {
        warnings.insert(format!("title_unmatched:{unmatched}"));
    }
    Ok(())
}

/// Normalized text key for title matching: lowercase, alphanumeric only
/// (Unicode-aware, so CJK titles keep their characters).
#[must_use]
pub fn normalize_key(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// Prefixes each heading's markdown line with `#`/`##` by normalized
/// containment — a line matches when its normalized form CONTAINS the
/// title's normalized form (the decode may carry extra decoration; the
/// reverse direction is deliberately NOT accepted: a short line inside a
/// long title would hijack the match). Returns the rewritten markdown plus
/// (matched, unmatched) counts. Already-heading lines and lines consumed
/// by an earlier title never match twice.
#[must_use]
pub fn apply_heading_prefixes(markdown: &str, headings: &[(u8, String)]) -> (String, usize, usize) {
    if headings.is_empty() {
        return (markdown.to_owned(), 0, 0);
    }
    let mut lines: Vec<String> = markdown.split_inclusive('\n').map(str::to_owned).collect();
    let mut consumed = std::collections::BTreeSet::new();
    let mut matched = 0usize;
    let mut unmatched = 0usize;
    for &(level, ref key) in headings {
        let mut hit: Option<usize> = None;
        for (index, line) in lines.iter().enumerate() {
            if consumed.contains(&index) || line.trim_start().starts_with('#') {
                continue;
            }
            let line_key = normalize_key(line);
            if line_key.is_empty() {
                continue;
            }
            if line_key.contains(key.as_str()) {
                hit = Some(index);
                break;
            }
        }
        match hit {
            Some(index) => {
                let prefix = if level == 1 { "# " } else { "## " };
                lines[index] = format!("{prefix}{}", lines[index]);
                consumed.insert(index);
                matched += 1;
            }
            None => unmatched += 1,
        }
    }
    (lines.concat(), matched, unmatched)
}

/// Splices routed table fragments into the page markdown at their reading
/// positions: each table's bbox top edge maps to a vertical fraction of the
/// page height, the fraction maps onto the markdown line axis, and the
/// fragment inserts at the nearest following blank-line block boundary (the
/// block visually below the table's top edge). A page whose markdown is
/// blank (a pure-table page) comes back as the tables alone.
#[must_use]
pub fn splice_tables_at_reading_positions(
    markdown: &str,
    page_height: u32,
    tables: &[([u32; 4], String)],
) -> String {
    if tables.is_empty() {
        return markdown.to_owned();
    }
    let mut sorted: Vec<&([u32; 4], String)> = tables.iter().collect();
    sorted.sort_by_key(|(bbox, _)| (bbox[1], bbox[0]));
    if markdown.trim().is_empty() {
        let mut out = String::new();
        for (_, fragment) in sorted {
            out.push_str(fragment);
            out.push('\n');
        }
        return out;
    }
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let total = lines.len();
    let block_starts: std::collections::BTreeSet<usize> = (0..total)
        .filter(|&index| index == 0 || lines[index - 1].trim().is_empty())
        .collect();
    // Clamp: fragments never land BEFORE the first content block. The
    // dominant page structure puts a heading/title above a page-top table;
    // inserting ahead of it inverts the GT reading order (title after
    // table) for a fraction-of-a-page guess.
    let first_content = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(0);
    let min_slot = block_starts
        .range(first_content + 1..)
        .next()
        .map(|start| start.saturating_sub(1))
        .unwrap_or(total);
    let mut insertions: std::collections::BTreeMap<usize, Vec<&str>> =
        std::collections::BTreeMap::new();
    for &(bbox, ref fragment) in sorted {
        let fraction = if page_height == 0 {
            0.0
        } else {
            f64::from(bbox[1]) / f64::from(page_height)
        };
        let target_line =
            usize::try_from((fraction * total as f64).round() as i64).unwrap_or(total);
        let block_start = nearest_block_start_at_or_after(&block_starts, target_line);
        // Insert on the blank-line slot preceding the block start; the slot
        // keeps blank-line separation on both sides of the fragment.
        let at = block_start.saturating_sub(1).max(min_slot);
        insertions.entry(at).or_default().push(fragment.as_str());
    }
    let mut out = String::with_capacity(markdown.len());
    // One past the end carries page-bottom insertions.
    #[allow(clippy::needless_range_loop)]
    for index in 0..=total {
        if let Some(fragments) = insertions.get(&index) {
            for fragment in fragments {
                out.push_str(fragment);
                out.push('\n');
            }
        }
        if index < total {
            out.push_str(lines[index]);
        }
    }
    out
}

fn nearest_block_start_at_or_after(
    block_starts: &std::collections::BTreeSet<usize>,
    target_line: usize,
) -> usize {
    block_starts
        .range(target_line..)
        .next()
        .copied()
        .unwrap_or(target_line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::prompt::DEFAULT_MAX_OUTPUT_TOKENS;

    struct FakeSource {
        boxes: Vec<RegionBox>,
    }

    impl RegionSource for FakeSource {
        fn detect_regions(
            &mut self,
            _width: u32,
            _height: u32,
            _rgb8: &[u8],
        ) -> Result<Vec<RegionBox>, LayoutIoError> {
            Ok(self.boxes.clone())
        }
    }

    struct FakeDecoder {
        table_raw: String,
    }

    impl RoutedRegionDecoder for FakeDecoder {
        fn decode_table(
            &mut self,
            _ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: self.table_raw.clone(),
                retried: false,
            })
        }

        fn decode_formula(
            &mut self,
            _ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: String::new(),
                retried: false,
            })
        }

        fn decode_title(
            &mut self,
            _ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<String> {
            Ok(String::new())
        }

        fn decode_text(
            &mut self,
            _ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: String::new(),
                retried: false,
            })
        }

        fn prompts(&self) -> RegionPrompts {
            RegionPrompts::paddle()
        }
    }

    fn page(width: u32, height: u32) -> RenderedPage {
        RenderedPage::new(
            width,
            height,
            vec![128_u8; usize::try_from(width * height * 3).unwrap()],
        )
        .expect("page renders")
    }

    fn artifact() -> PageArtifactResult {
        PageArtifactResult {
            regions_json: String::new(),
            png: None,
            markdown: "body text\n".to_owned(),
            page_json: String::new(),
            truncated: false,
            degenerated: false,
            warnings: Vec::new(),
            think_blocks_stripped: 0,
            raw_output: String::new(),
            reread_tables: 0,
            reread_replaced: 0,
            reread_detail_json: String::new(),
            trigger_state_json: String::new(),
        }
    }

    #[test]
    fn routes_detected_tables_into_spliced_html() {
        let mut source = FakeSource {
            boxes: vec![
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 10, 100, 80],
                },
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 200, 100, 260],
                },
            ],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        assert_eq!(plan.tables.len(), 2);
        assert!(plan.formulas.is_empty() && plan.titles.is_empty());
        let mut decoder = FakeDecoder {
            table_raw: "<fcel>a<nl><fcel>b<nl>".to_owned(),
        };
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(7, &plan, &mut artifact, &mut decoder, &mut warnings)
            .expect("routing succeeds");
        assert!(
            artifact.markdown.contains("<!-- ocrx:table-routing page=7"),
            "{}",
            artifact.markdown
        );
        assert_eq!(
            artifact.markdown.matches("<table>").count(),
            2,
            "{}",
            artifact.markdown
        );
        assert!(artifact.markdown.contains("ordinal=0"));
        assert!(artifact.markdown.contains("ordinal=1"));
        assert!(warnings.contains("table_routed:2"), "warnings={warnings:?}");
        assert!(artifact.markdown.contains("<td>a</td>"));
        // The clamp: the single content block outranks the fraction anchor,
        // so both fragments splice after "body text".
        assert!(
            artifact
                .markdown
                .starts_with("body text\n<!-- ocrx:table-routing page=7 ordinal=0"),
            "{}",
            artifact.markdown
        );
    }

    #[test]
    fn splice_puts_fragments_at_their_reading_positions() {
        // 10 markdown blocks over a 1000px page; a table whose top edge sits
        // at 500px splices at the block start at/after the 50% line.
        let markdown = "b0\n\nb1\n\nb2\n\nb3\n\nb4\n\nb5\n\nb6\n\nb7\n\nb8\n\nb9\n";
        let fragment = "<!-- t -->\n<table></table>".to_owned();
        let spliced =
            splice_tables_at_reading_positions(markdown, 1000, &[([0, 500, 100, 600], fragment)]);
        assert!(
            spliced.contains("b4\n<!-- t -->\n<table></table>\n\nb5"),
            "{}",
            spliced
        );
        assert!(
            spliced.find("<!-- t -->").expect("fragment") < spliced.find("b5").expect("tail"),
            "fragment lands above the post-table block"
        );
    }

    #[test]
    fn splice_on_a_blank_page_returns_the_tables_alone() {
        let spliced = splice_tables_at_reading_positions(
            "  \n",
            600,
            &[([0, 10, 100, 80], "<!-- t0 -->\n<table></table>".to_owned())],
        );
        assert_eq!(spliced, "<!-- t0 -->\n<table></table>\n");
    }

    #[test]
    fn splice_without_tables_is_identity() {
        let markdown = "body\n";
        assert_eq!(
            splice_tables_at_reading_positions(markdown, 600, &[]),
            markdown
        );
    }

    #[test]
    fn splice_never_lands_before_the_first_content_block() {
        // A page-top table must not invert the GT reading order against the
        // heading above it — it clamps to the slot after the first block.
        let markdown = "# Title\n\nb1\n\nb2\n";
        let spliced = splice_tables_at_reading_positions(
            markdown,
            1000,
            &[([0, 30, 400, 300], "<!-- t -->\n<table></table>".to_owned())],
        );
        assert!(
            spliced.starts_with("# Title\n<!-- t -->\n<table></table>\n\nb1"),
            "{}",
            spliced
        );
    }

    #[test]
    fn formula_fragments_splice_as_display_blocks() {
        // The formula ARM is disabled at plan time (FORMULA_ROUTING_ENABLED
        // NO-GO); this test keeps the fragment machinery honest for the day
        // it is re-enabled — the plan is built directly.
        let plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            formulas: vec![PlannedRegion {
                bbox: [10, 100, 200, 130],
                crop: page(90, 30),
            }],
            ..PageRoutingPlan::default()
        };
        assert_eq!(plan.white_out_boxes(), vec![[10, 100, 200, 130]]);
        struct FormulaDecoder;
        impl RoutedRegionDecoder for FormulaDecoder {
            fn decode_table(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("no tables planned")
            }
            fn decode_formula(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                Ok(TaskDecodeOutput {
                    raw: "E = mc^2".to_owned(),
                    retried: false,
                })
            }
            fn decode_title(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<String> {
                Ok(String::new())
            }
            fn decode_text(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("fallback not exercised here")
            }
            fn prompts(&self) -> RegionPrompts {
                RegionPrompts::paddle()
            }
        }
        let mut artifact = artifact();
        artifact.markdown = "head text\n\nmid text\n\ntail text\n".to_owned();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(2, &plan, &mut artifact, &mut FormulaDecoder, &mut warnings)
            .expect("routing succeeds");
        assert!(
            artifact.markdown.contains("$$\nE = mc^2\n$$"),
            "{}",
            artifact.markdown
        );
        assert!(
            artifact
                .markdown
                .contains("<!-- ocrx:formula-routing page=2")
        );
        assert!(warnings.contains("formula_routed:1"));
    }

    #[test]
    fn formula_regions_are_not_planned_while_the_arm_is_disabled() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: ocrx_layout::DISPLAY_FORMULA_CLASS_ID,
                bbox: [10, 100, 200, 130],
            }],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        assert!(
            plan.formulas.is_empty() && plan.is_empty(),
            "disabled arm plans nothing (byte-identical path)"
        );
    }

    #[test]
    fn heading_prefixes_mark_the_matching_lines() {
        let markdown = "plain line\n\nThe Introduction\n\nanother\n\n## already heading\n";
        let headings = vec![(2_u8, "theintroduction".to_owned())];
        let (out, matched, unmatched) = apply_heading_prefixes(markdown, &headings);
        assert_eq!(matched, 1);
        assert_eq!(unmatched, 0);
        assert!(out.contains("## The Introduction"), "{}", out);
        assert!(out.contains("plain line\n"), "{}", out);
        assert!(out.contains("## already heading"), "{}", out);
    }

    #[test]
    fn strip_math_delimiters_removes_one_wrapping_pair() {
        assert_eq!(strip_math_delimiters("\\[f:x\\]"), "f:x");
        assert_eq!(strip_math_delimiters("\\(E=mc^2\\)"), "E=mc^2");
        assert_eq!(strip_math_delimiters("$$x$$"), "x");
        assert_eq!(strip_math_delimiters("$x$"), "x");
        assert_eq!(strip_math_delimiters("bare"), "bare");
        // Multi-formula answers never get mangled.
        assert_eq!(strip_math_delimiters("$a$ + $b$"), "$a$ + $b$");
    }

    #[test]
    fn heading_prefixes_report_unmatched_and_never_double_mark() {
        let markdown = "body\n";
        let headings = vec![(1_u8, "nosuchtitle".to_owned())];
        let (out, matched, unmatched) = apply_heading_prefixes(markdown, &headings);
        assert_eq!(out, markdown);
        assert_eq!((matched, unmatched), (0, 1));
        // A consumed line never matches a second title.
        let (out2, matched2, _) = apply_heading_prefixes(
            "Terms of Use\n",
            &[
                (1_u8, "termsofuse".to_owned()),
                (2_u8, "termsofuse".to_owned()),
            ],
        );
        assert_eq!(matched2, 1, "second title skips the consumed line");
        assert_eq!(out2.matches('#').count(), 1, "{out2}");
    }

    #[test]
    fn routed_titles_gain_heading_prefixes_in_place() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: ocrx_layout::DOC_TITLE_CLASS_ID,
                bbox: [10, 50, 150, 70],
            }],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        struct TitleDecoder;
        impl RoutedRegionDecoder for TitleDecoder {
            fn decode_table(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("no tables planned")
            }
            fn decode_formula(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("no formulas planned")
            }
            fn decode_title(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<String> {
                Ok("Annual Report 2024".to_owned())
            }
            fn decode_text(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("fallback not exercised here")
            }
            fn prompts(&self) -> RegionPrompts {
                RegionPrompts::paddle()
            }
        }
        let mut artifact = artifact();
        artifact.markdown = "intro\n\nAnnual Report 2024\n\nbody\n".to_owned();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(1, &plan, &mut artifact, &mut TitleDecoder, &mut warnings)
            .expect("routing succeeds");
        assert!(
            artifact.markdown.contains("# Annual Report 2024"),
            "{}",
            artifact.markdown
        );
        assert!(
            warnings.contains("title_routed:1"),
            "{}",
            warnings.iter().next().unwrap()
        );
    }

    #[test]
    fn empty_plan_leaves_the_artifact_byte_identical() {
        let mut source = FakeSource { boxes: Vec::new() };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        assert!(plan.is_empty());
        let mut decoder = FakeDecoder {
            table_raw: String::new(),
        };
        let mut artifact = artifact();
        let before = artifact.markdown.clone();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(1, &plan, &mut artifact, &mut decoder, &mut warnings)
            .expect("routing succeeds");
        assert_eq!(artifact.markdown, before);
        assert!(warnings.is_empty());
    }

    #[test]
    fn empty_cell_token_output_counts_as_skipped() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: ocrx_layout::TABLE_CLASS_ID,
                bbox: [10, 10, 100, 80],
            }],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        let mut decoder = FakeDecoder {
            table_raw: "no tokens".to_owned(),
        };
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(1, &plan, &mut artifact, &mut decoder, &mut warnings)
            .expect("routing succeeds");
        assert_eq!(artifact.markdown, "body text\n");
        assert!(warnings.contains("table_routed_skipped:1"));
    }

    #[test]
    fn crops_are_passed_to_the_decoder_with_region_dimensions() {
        // The decoder receives the CROPPED region (its own width/height),
        // not the full-page bitmap.
        struct RecordingDecoder {
            seen: Vec<(usize, u32, u32, usize)>,
        }
        impl RoutedRegionDecoder for RecordingDecoder {
            fn decode_table(
                &mut self,
                ordinal: usize,
                crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                self.seen
                    .push((ordinal, crop.width, crop.height, crop.rgb8.len()));
                Ok(TaskDecodeOutput {
                    raw: "<fcel>x<nl>".to_owned(),
                    retried: false,
                })
            }
            fn decode_formula(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("no formulas planned")
            }
            fn decode_title(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<String> {
                unreachable!("no titles planned")
            }
            fn decode_text(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                unreachable!("no text regions planned")
            }
            fn prompts(&self) -> RegionPrompts {
                RegionPrompts::paddle()
            }
        }
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: ocrx_layout::TABLE_CLASS_ID,
                bbox: [20, 30, 110, 130],
            }],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        let mut decoder = RecordingDecoder { seen: Vec::new() };
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(3, &plan, &mut artifact, &mut decoder, &mut warnings)
            .expect("routing succeeds");
        // crop_region rounds the bbox exactly: 90x100 px, 27000 bytes.
        assert_eq!(decoder.seen, vec![(0, 90, 100, 27_000)]);
        let _ = warnings;
    }

    #[test]
    fn white_out_fills_regions_with_pure_white_clamped() {
        let mut image = page(10, 10);
        white_out(&mut image, &[[2, 2, 5, 5], [8, 8, 20, 20]]);
        let pixel = |x: u32, y: u32| image.rgb8[(y * 10 * 3 + x * 3) as usize];
        assert_eq!(pixel(1, 1), 128, "outside untouched");
        assert_eq!(pixel(3, 3), 255, "inside white");
        assert_eq!(pixel(4, 4), 255, "inside white");
        assert_eq!(pixel(5, 5), 128, "exclusive end untouched");
        assert_eq!(pixel(9, 9), 255, "clamped tail white");
    }

    #[test]
    fn plan_splits_classes_sorts_and_levels_titles() {
        let mut source = FakeSource {
            boxes: vec![
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 300, 200, 400],
                },
                RegionBox {
                    class_id: ocrx_layout::DISPLAY_FORMULA_CLASS_ID,
                    bbox: [10, 100, 200, 130],
                },
                RegionBox {
                    class_id: ocrx_layout::PARAGRAPH_TITLE_CLASS_ID,
                    bbox: [10, 200, 150, 220],
                },
                RegionBox {
                    class_id: ocrx_layout::DOC_TITLE_CLASS_ID,
                    bbox: [10, 50, 150, 70],
                },
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 50, 200, 90],
                },
            ],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        assert_eq!(plan.tables.len(), 2);
        assert_eq!(
            plan.tables[0].bbox,
            [10, 50, 200, 90],
            "tables sorted top first"
        );
        assert_eq!(plan.tables[1].bbox, [10, 300, 200, 400]);
        assert!(
            plan.formulas.is_empty(),
            "formula arm disabled — regions ignored"
        );
        assert_eq!(plan.titles.len(), 2);
        assert_eq!(plan.titles[0].level, 1, "doc title sorts first by y");
        assert_eq!(plan.titles[1].level, 2);
        assert_eq!(
            plan.white_out_boxes().len(),
            2,
            "tables white-out, titles do not"
        );
    }

    #[test]
    fn default_token_budget_follows_the_platform_constant() {
        assert_eq!(DEFAULT_MAX_OUTPUT_TOKENS, 16_384);
    }

    /// A scripted session popping queued responses in order; captures every
    /// request for assertions.
    struct ScriptedSession {
        queue: std::cell::RefCell<Vec<ocrx_inference_api::TaskResponse>>,
        captured: std::cell::RefCell<Vec<ocrx_inference_api::TaskRequest>>,
        identity: ocrx_inference_api::InferenceIdentity,
    }

    impl ScriptedSession {
        fn new(responses: Vec<ocrx_inference_api::TaskResponse>) -> Self {
            Self {
                queue: std::cell::RefCell::new(responses),
                captured: std::cell::RefCell::new(Vec::new()),
                identity: crate::test_support::identity(),
            }
        }
    }

    impl ocrx_inference_api::InferenceSession for ScriptedSession {
        fn identity(&self) -> &ocrx_inference_api::InferenceIdentity {
            &self.identity
        }

        fn telemetry(&self) -> ocrx_inference_api::RuntimeTelemetry {
            ocrx_inference_api::RuntimeTelemetry::default()
        }

        fn step_profile(&self) -> Option<ocrx_inference_api::StepProfile> {
            None
        }

        fn submit(
            &mut self,
            request: ocrx_inference_api::TaskRequest,
            _cancellation: &CancellationToken,
            _progress: &mut dyn FnMut(ocrx_primitives::GenerationProgress),
        ) -> Result<ocrx_inference_api::TaskResponse, ocrx_inference_api::InferenceError> {
            self.captured.borrow_mut().push(request);
            let mut queue = self.queue.borrow_mut();
            if queue.is_empty() {
                return Err(ocrx_inference_api::InferenceError::BackendExecution(
                    "empty script".into(),
                ));
            }
            Ok(queue.remove(0))
        }
    }

    fn response(raw: &str, finish: FinishReason) -> ocrx_inference_api::TaskResponse {
        ocrx_inference_api::TaskResponse {
            text: raw.to_owned(),
            raw_text: raw.to_owned(),
            finish_reason: finish,
            usage: ocrx_inference_api::TokenUsage::default(),
            think_blocks_stripped: 0,
            decode_echo: ocrx_inference_api::DecodeEcho::default(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn table_decode_retries_a_repetition_loop_with_the_sampling_chain() {
        let mut session = ScriptedSession::new(vec![
            // First call: repetition loop → retry path.
            response(
                "<fcel>a<nl><fcel>a<nl><fcel>a<nl>",
                FinishReason::RepetitionLoop,
            ),
            // Retry: proper structure.
            response("<fcel>a<nl><fcel>b<nl>", FinishReason::Eos),
        ]);
        let crop = page(10, 10);
        let output = {
            let mut decoder = SessionRegionDecoder {
                session: &mut session,
                max_output_tokens: 0,
                page: 1,
                prompts: RegionPrompts::paddle(),
                slanet: None,
            };
            decoder.decode_table(0, &crop).expect("decode succeeds")
        };
        assert!(output.retried);
        assert_eq!(output.raw, "<fcel>a<nl><fcel>b<nl>");
    }

    #[test]
    fn table_decode_retry_rejects_a_still_empty_retry_and_keeps_greedy_fallback() {
        let mut session = ScriptedSession::new(vec![
            response("garbage", FinishReason::Eos), // HTML-empty → retry
            response("still garbage", FinishReason::Eos),
        ]);
        let crop = page(10, 10);
        let output = {
            let mut decoder = SessionRegionDecoder {
                session: &mut session,
                max_output_tokens: 0,
                page: 2,
                prompts: RegionPrompts::paddle(),
                slanet: None,
            };
            decoder.decode_table(0, &crop).expect("decode succeeds")
        };
        assert!(output.retried);
        assert_eq!(
            output.raw, "garbage",
            "greedy fallback wins when the retry has no structure either"
        );
    }

    #[test]
    fn clean_table_decodes_never_retry() {
        let mut session =
            ScriptedSession::new(vec![response("<fcel>a<nl><fcel>b<nl>", FinishReason::Eos)]);
        let crop = page(10, 10);
        let output = {
            let mut decoder = SessionRegionDecoder {
                session: &mut session,
                max_output_tokens: 0,
                page: 3,
                prompts: RegionPrompts::paddle(),
                slanet: None,
            };
            decoder.decode_table(0, &crop).expect("decode succeeds")
        };
        assert!(!output.retried);
    }

    #[test]
    fn retries_carry_the_frozen_sampling_chain_and_image_ids_are_per_region() {
        let mut session = ScriptedSession::new(vec![
            response("", FinishReason::RepetitionLoop),
            response("E = mc^2", FinishReason::Eos),
        ]);
        let crop = page(10, 10);
        let output = {
            let mut decoder = SessionRegionDecoder {
                session: &mut session,
                max_output_tokens: 0,
                page: 9,
                prompts: RegionPrompts::paddle(),
                slanet: None,
            };
            decoder.decode_formula(4, &crop).expect("decode succeeds")
        };
        assert_eq!(output.raw, "E = mc^2");
        assert!(output.retried);
        let captured = session.captured.borrow();
        assert_eq!(captured.len(), 2);
        assert_eq!(
            captured[0].images[0].id, "page-9-formula-4",
            "region-scoped image id keys the session"
        );
        assert!(captured[0].retry_sampling.is_none(), "greedy first");
        let sampling = captured[1].retry_sampling.expect("retry carries sampling");
        assert_eq!(sampling.repeat_penalty_milli, 1_200);
        assert_eq!(sampling.penalty_window, 64);
        let greedy = captured[0].generation;
        assert_eq!(greedy.temperature_milli, 0);
        assert!(!greedy.thinking);
    }

    #[test]
    fn title_decode_is_a_single_greedy_call() {
        let mut session =
            ScriptedSession::new(vec![response("Annual Report 2024", FinishReason::Eos)]);
        let crop = page(10, 10);
        let text = {
            let mut decoder = SessionRegionDecoder {
                session: &mut session,
                max_output_tokens: 0,
                page: 5,
                prompts: RegionPrompts::paddle(),
                slanet: None,
            };
            decoder.decode_title(2, &crop).expect("decode succeeds")
        };
        assert_eq!(text, "Annual Report 2024");
        let captured = session.captured.borrow();
        assert_eq!(captured.len(), 1, "no retry channel for titles");
        assert_eq!(captured[0].images[0].id, "page-5-title-2");
        assert!(captured[0].retry_sampling.is_none());
    }

    #[test]
    fn xy_cut_reads_two_columns_left_then_right() {
        let boxes: Vec<[u32; 4]> = vec![
            [210, 50, 390, 550], // right column (declared first on purpose)
            [10, 50, 190, 550],  // left column
        ];
        assert_eq!(reading_order_xy_cut(&boxes), vec![1, 0]);
    }

    #[test]
    fn xy_cut_places_a_masthead_above_the_columns() {
        let boxes: Vec<[u32; 4]> = vec![
            [210, 60, 390, 550], // right column
            [10, 0, 390, 40],    // full-width masthead (blocks the x cut)
            [10, 60, 190, 550],  // left column
        ];
        assert_eq!(reading_order_xy_cut(&boxes), vec![1, 2, 0]);
    }

    #[test]
    fn xy_cut_orders_stacked_rows_within_a_column() {
        // Two stacked boxes per column; the classic newspaper nested shape.
        let boxes: Vec<[u32; 4]> = vec![
            [10, 300, 190, 550],  // left bottom
            [210, 0, 390, 250],   // right top
            [10, 0, 190, 250],    // left top
            [210, 300, 390, 550], // right bottom
        ];
        assert_eq!(reading_order_xy_cut(&boxes), vec![2, 0, 1, 3]);
    }

    #[test]
    fn xy_cut_leaf_keeps_reading_sort_for_gapless_sets() {
        let boxes: Vec<[u32; 4]> = vec![
            [0, 100, 100, 200],
            [50, 0, 150, 120], // overlaps both axes — no clean cut anywhere
            [20, 150, 120, 300],
        ];
        // No clean cut: leaves fall back to (y0, x0).
        assert_eq!(reading_order_xy_cut(&boxes), vec![1, 0, 2]);
    }

    struct FallbackDecoder {
        text: Vec<String>,
        titles: Vec<String>,
        tables: Vec<String>,
        retried_ordinal: Option<usize>,
    }

    impl RoutedRegionDecoder for FallbackDecoder {
        fn decode_table(
            &mut self,
            ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: self.tables[ordinal].clone(),
                retried: self.retried_ordinal == Some(ordinal),
            })
        }

        fn prompts(&self) -> RegionPrompts {
            RegionPrompts::paddle()
        }

        fn decode_formula(
            &mut self,
            _ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: String::new(),
                retried: false,
            })
        }

        fn decode_title(
            &mut self,
            ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<String> {
            Ok(self.titles[ordinal].clone())
        }

        fn decode_text(
            &mut self,
            ordinal: usize,
            _crop: &RenderedPage,
        ) -> std::io::Result<TaskDecodeOutput> {
            Ok(TaskDecodeOutput {
                raw: self.text[ordinal].clone(),
                retried: self.retried_ordinal == Some(ordinal),
            })
        }
    }

    fn fallback_plan() -> PageRoutingPlan {
        let mut plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            ..PageRoutingPlan::default()
        };
        plan.titles.push(PlannedTitle {
            bbox: [10, 0, 390, 40],
            level: 1,
            crop: page(380, 40),
        });
        plan.tables.push(PlannedRegion {
            bbox: [10, 560, 390, 590],
            crop: page(380, 30),
        });
        plan
    }

    #[test]
    fn fallback_replaces_degenerated_markdown_with_region_assembly() {
        // Newspaper shape: masthead + two text columns (detected on the
        // white-outed bitmap) + plan-borne title/table.
        let mut source = FakeSource {
            boxes: vec![
                RegionBox {
                    class_id: 22, // text
                    bbox: [210, 60, 390, 550],
                },
                RegionBox {
                    class_id: 14, // image — never decoded
                    bbox: [0, 0, 1, 1],
                },
                RegionBox {
                    class_id: 22, // text
                    bbox: [10, 60, 190, 550],
                },
            ],
        };
        let mut decoder = FallbackDecoder {
            text: vec![
                "left column body".to_owned(),
                "right column body".to_owned(),
            ],
            titles: vec!["Masthead".to_owned()],
            tables: vec!["<fcel>a<nl>".to_owned()],
            retried_ordinal: None,
        };
        let mut artifact = artifact();
        artifact.degenerated = true;
        artifact.markdown = "garbled interleaved columns...".to_owned();
        let mut warnings = BTreeSet::new();
        let replaced = try_degeneration_fallback(
            9,
            &page(400, 600),
            &fallback_plan(),
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::Degenerate,
        )
        .expect("fallback succeeds");
        assert!(replaced);
        assert!(
            artifact.markdown.starts_with(
                "# Masthead\n\nleft column body\n\nright column body\n\n\
                 <!-- ocrx:table-routing page=9 ordinal=0 bbox=10,560,390,590 -->\n"
            ),
            "{}",
            artifact.markdown
        );
        assert!(artifact.markdown.contains("<td>a</td>"));
        assert!(artifact.markdown.ends_with('\n'));
        assert!(!artifact.degenerated && !artifact.truncated);
        assert!(warnings.contains("degeneration_fallback:4"), "{warnings:?}");
    }

    #[test]
    fn fallback_counts_retried_regions() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: 22, // text
                bbox: [10, 60, 190, 550],
            }],
        };
        let mut decoder = FallbackDecoder {
            text: vec!["rescued body".to_owned()],
            titles: Vec::new(),
            tables: Vec::new(),
            retried_ordinal: Some(0),
        };
        let mut artifact = artifact();
        artifact.degenerated = true;
        let mut warnings = BTreeSet::new();
        let plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            ..PageRoutingPlan::default()
        };
        let replaced = try_degeneration_fallback(
            3,
            &page(400, 600),
            &plan,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::Degenerate,
        )
        .expect("fallback succeeds");
        assert!(replaced);
        assert!(
            warnings.contains("degeneration_fallback_retried:1"),
            "{warnings:?}"
        );
        assert_eq!(artifact.markdown, "rescued body\n");
    }

    #[test]
    fn fallback_keeps_the_page_when_no_region_decodes() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: 22, // text
                bbox: [10, 60, 190, 550],
            }],
        };
        let mut decoder = FallbackDecoder {
            text: vec![String::new()],
            titles: Vec::new(),
            tables: Vec::new(),
            retried_ordinal: None,
        };
        let mut artifact = artifact();
        artifact.degenerated = true;
        let before = artifact.markdown.clone();
        let mut warnings = BTreeSet::new();
        let plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            ..PageRoutingPlan::default()
        };
        let replaced = try_degeneration_fallback(
            3,
            &page(400, 600),
            &plan,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::Degenerate,
        )
        .expect("fallback succeeds");
        assert!(!replaced);
        assert_eq!(artifact.markdown, before);
        assert!(artifact.degenerated, "still degenerated — original path");
        assert!(warnings.is_empty());
    }

    #[test]
    fn fallback_text_filter_ignores_non_text_classes() {
        // Only the `text` class decode runs; image/chart/seal boxes are
        // never passed to the decoder (it panics beyond the scripted vec).
        let mut source = FakeSource {
            boxes: vec![
                RegionBox {
                    class_id: 14, // image
                    bbox: [10, 60, 190, 300],
                },
                RegionBox {
                    class_id: 3, // chart
                    bbox: [10, 320, 190, 500],
                },
                RegionBox {
                    class_id: 21, // table (plan-borne, not re-detected)
                    bbox: [10, 560, 390, 590],
                },
                RegionBox {
                    class_id: 22, // text
                    bbox: [10, 60, 190, 550],
                },
            ],
        };
        let mut decoder = FallbackDecoder {
            text: vec!["only text".to_owned()],
            titles: Vec::new(),
            tables: vec!["<fcel>a<nl>".to_owned()],
            retried_ordinal: None,
        };
        let mut artifact = artifact();
        artifact.degenerated = true;
        let mut warnings = BTreeSet::new();
        let replaced = try_degeneration_fallback(
            1,
            &page(400, 600),
            &PageRoutingPlan::default(),
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::Degenerate,
        )
        .expect("fallback succeeds");
        assert!(replaced);
        assert_eq!(artifact.markdown, "only text\n");
        assert!(warnings.contains("degeneration_fallback:1"));
    }

    #[test]
    fn oversized_table_boxes_are_left_unrouted() {
        let mut source = FakeSource {
            boxes: vec![
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 10, 190, 590], // 180x580 of 400x600 = 43.5%
                },
                RegionBox {
                    class_id: ocrx_layout::TABLE_CLASS_ID,
                    bbox: [10, 10, 150, 200], // 140x190 of 400x600 = 11%
                },
            ],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        // The guard is DISABLED (NO-GO 2026-12-12): every box routes.
        assert_eq!(plan.tables.len(), 2, "guard off — both boxes route");
        assert_eq!(plan.oversized_tables_skipped, 0);
        assert!(
            is_oversized_table(&[0, 0, 399, 599], 400, 600),
            "a near-page-size box fires the guard"
        );
        assert!(
            is_oversized_table(&[0, 0, 400, 240], 400, 600),
            "40% exactly fires"
        );
        assert!(!is_oversized_table(&[0, 0, 400, 239], 400, 600));
    }

    #[test]
    fn thin_detection_counts_non_whitespace_chars() {
        assert!(is_suspiciously_thin(""));
        assert!(is_suspiciously_thin("## 标题\n\n98\n"));
        assert!(is_suspiciously_thin(&"x".repeat(249)));
        assert!(!is_suspiciously_thin(&"x".repeat(250)));
        // Whitespace-only markdown is maximally thin (zero content chars).
        assert!(is_suspiciously_thin(&" \n\t".repeat(500)));
    }

    #[test]
    fn thin_mode_replaces_when_the_assembly_carries_more_text() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: 22, // text
                bbox: [10, 60, 190, 550],
            }],
        };
        let mut decoder = FallbackDecoder {
            text: vec!["full body text recovered from the region crop".to_owned()],
            titles: Vec::new(),
            tables: Vec::new(),
            retried_ordinal: None,
        };
        let mut artifact = artifact();
        artifact.markdown = "## heading only\n".to_owned(); // thin, no flags
        let mut warnings = BTreeSet::new();
        let plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            ..PageRoutingPlan::default()
        };
        let replaced = try_degeneration_fallback(
            3,
            &page(400, 600),
            &plan,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::ThinOutput,
        )
        .expect("fallback succeeds");
        assert!(replaced);
        assert!(artifact.markdown.contains("full body text"));
        assert!(warnings.contains("thin_output_rescue:1"), "{warnings:?}");
        assert!(!artifact.degenerated && !artifact.truncated);
    }

    #[test]
    fn thin_mode_keeps_the_page_when_the_assembly_is_not_bigger() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: 22, // text
                bbox: [10, 60, 190, 550],
            }],
        };
        let mut decoder = FallbackDecoder {
            text: vec!["short".to_owned()], // fewer chars than the original
            titles: Vec::new(),
            tables: Vec::new(),
            retried_ordinal: None,
        };
        let mut artifact = artifact();
        artifact.markdown = "## heading only\n".to_owned();
        let before = artifact.markdown.clone();
        let mut warnings = BTreeSet::new();
        let plan = PageRoutingPlan {
            page_width: 400,
            page_height: 600,
            ..PageRoutingPlan::default()
        };
        let replaced = try_degeneration_fallback(
            3,
            &page(400, 600),
            &plan,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
            FallbackMode::ThinOutput,
        )
        .expect("fallback succeeds");
        assert!(!replaced);
        assert_eq!(artifact.markdown, before);
        assert!(warnings.is_empty());
    }

    #[test]
    fn tagless_html_table_is_spliced_not_skipped() {
        let mut source = FakeSource {
            boxes: vec![RegionBox {
                class_id: ocrx_layout::TABLE_CLASS_ID,
                bbox: [10, 100, 390, 300],
            }],
        };
        let image = page(400, 600);
        let plan = plan_page_routing(&mut source, &image).expect("plan succeeds");
        struct TaglessHtmlDecoder {
            table_html: String,
        }
        impl RoutedRegionDecoder for TaglessHtmlDecoder {
            fn decode_table(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                Ok(TaskDecodeOutput {
                    raw: self.table_html.clone(),
                    retried: false,
                })
            }
            fn decode_formula(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                Ok(TaskDecodeOutput {
                    raw: String::new(),
                    retried: false,
                })
            }
            fn decode_title(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<String> {
                Ok(String::new())
            }
            fn decode_text(
                &mut self,
                _ordinal: usize,
                _crop: &RenderedPage,
            ) -> std::io::Result<TaskDecodeOutput> {
                Ok(TaskDecodeOutput {
                    raw: String::new(),
                    retried: false,
                })
            }
            fn prompts(&self) -> RegionPrompts {
                RegionPrompts::tagless("unused-whole-page-prompt")
            }
        }
        let mut decoder = TaglessHtmlDecoder {
            table_html: "<table><tr><td>7.3%</td><td>2.1%</td></tr></table>".to_owned(),
        };
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_routing_plan(4, &plan, &mut artifact, &mut decoder, &mut warnings)
            .expect("routing succeeds");
        assert!(
            artifact.markdown.contains("<td>7.3%</td>"),
            "{}",
            artifact.markdown
        );
        assert!(
            !warnings.iter().any(|w| w.contains("table_routed_skipped")),
            "tag-less HTML must not land in skipped: {warnings:?}"
        );
        assert!(warnings.contains("table_routed:1"), "{warnings:?}");
    }
}
