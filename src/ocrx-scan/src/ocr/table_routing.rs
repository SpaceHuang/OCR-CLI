//! Table/formula/title routing gate for the PaddleOCR-VL adapter (route-B
//! layout → region → task-tag routing), pipeline v2.
//!
//! The gate is split around the full-page decode (v2 surgery):
//!
//! **Pre-decode** ([`plan_page_routing`], post-render): the route-B layout
//! detector finds `table` / `display_formula` / `doc_title` /
//! `paragraph_title` regions; each region is cropped from the ORIGINAL
//! pixels into the [`PageRoutingPlan`]; table boxes are white-outed in the
//! page bitmap so the full-page decode stops transcribing table bodies as
//! garbled prose (that prose was the routed pages' text/reading-order
//! pollution).
//!
//! **Post-decode** ([`apply_routing_plan`]): planned tables decode through
//! the frozen `Table Recognition:` task tag (cell-token→HTML), formulas
//! through `Formula Recognition:` (LaTeX), titles through the plain `OCR:`
//! tag (a few tokens each) — and the outputs are assembled IN PLACE:
//! tables splice at their bbox-derived reading position between markdown
//! blocks, formulas replace same-ordinal `$$…$$` blocks (count mismatch →
//! page untouched), titles gain a `#`/`##` prefix on their normalized
//! match. Tables retry once through the frozen sampling chain when the
//! decode degenerated (repetition loop or HTML-empty).
//!
//! Pages without detected regions produce an empty plan: no white-out, no
//! extra VLM calls, byte-identical markdown (the v1 off-path contract).

use std::collections::BTreeSet;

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

/// Prompt identity for the checkpoint compatibility record.
pub const TABLE_ROUTING_PROMPT_ID: &str = "table-recognition";
pub const TABLE_ROUTING_PROMPT_VERSION: &str = "table-recognition-v1";

/// The routing-pipeline behavior version entering the checkpoint
/// compatibility record. v2 = white-out + in-place assembly + degeneration
/// retry (decode inputs change on routed pages, so a v1 checkpoint must
/// reprocess instead of silently reusing v1 markdown).
pub const TABLE_ROUTING_PIPELINE_VERSION: &str = "table-routing-v2";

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
}

impl PageRoutingPlan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.formulas.is_empty() && self.titles.is_empty()
    }

    /// The boxes white-outed before the full-page decode: tables only —
    /// formulas stay in the page (their routed LaTeX replaces the model's
    /// own `$$…$$` blocks by ordinal), titles stay too (only a `#` prefix
    /// is added to the existing line).
    #[must_use]
    pub fn white_out_boxes(&self) -> Vec<[u32; 4]> {
        self.tables.iter().map(|region| region.bbox).collect()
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
        plan.tables.push(PlannedRegion {
            bbox: region.bbox,
            crop: crop_at(&region.bbox)?,
        });
    }
    for region in by_class(ocrx_layout::DISPLAY_FORMULA_CLASS_ID) {
        plan.formulas.push(PlannedRegion {
            bbox: region.bbox,
            crop: crop_at(&region.bbox)?,
        });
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
}

/// Real decoder: rides the session exactly like the page recognizer, with
/// the frozen task-tag prompts and the adapter-default token budget.
pub struct SessionRegionDecoder<'s> {
    pub session: &'s mut dyn ocrx_inference_api::InferenceSession,
    pub max_output_tokens: u32,
    pub page: u32,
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
        let first = self.submit_decoded(TABLE_RECOGNITION_V1, image_id.clone(), crop, None)?;
        let first_raw = first.raw_text.trim().to_owned();
        let degenerate = first.finish_reason == FinishReason::RepetitionLoop
            || ocrx_paddleocrvl::html::cell_tokens_to_html(&first_raw).is_empty();
        if !degenerate {
            return Ok(TaskDecodeOutput {
                raw: first_raw,
                retried: false,
            });
        }
        let second = self.submit_decoded(
            TABLE_RECOGNITION_V1,
            image_id,
            crop,
            Some(frozen_retry_sampling()),
        )?;
        let second_raw = second.raw_text.trim().to_owned();
        // The retry wins only when it produced structure; otherwise the
        // greedy output stays the (skipped-channel) fallback.
        let raw = if ocrx_paddleocrvl::html::cell_tokens_to_html(&second_raw).is_empty() {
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
        let response = self.submit_decoded(TITLE_OCR_V1, image_id, crop, None)?;
        Ok(response.raw_text.trim().to_owned())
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
    apply_table_fragments(page, plan, artifact, decoder, warnings)?;
    apply_formula_replacements(plan, artifact, decoder, warnings)?;
    apply_title_headings(plan, artifact, decoder, warnings)?;
    Ok(())
}

/// v2 table assembly: decode planned tables and splice the HTML at each
/// table's bbox-derived reading position (v1 appended at page end).
fn apply_table_fragments<D>(
    page: u32,
    plan: &PageRoutingPlan,
    artifact: &mut PageArtifactResult,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
) -> std::io::Result<()>
where
    D: RoutedRegionDecoder + ?Sized,
{
    if plan.tables.is_empty() {
        return Ok(());
    }
    let mut routed = Vec::new();
    let mut skipped = 0usize;
    let mut retried = 0usize;
    for (ordinal, region) in plan.tables.iter().enumerate() {
        let output = decoder.decode_table(ordinal, &region.crop)?;
        if output.retried {
            retried += 1;
        }
        let html = ocrx_paddleocrvl::html::cell_tokens_to_html(&output.raw);
        if html.is_empty() {
            skipped += 1;
            continue;
        }
        routed.push((
            region.bbox,
            format_table_fragment(page, ordinal, region.bbox, &html),
        ));
    }
    if routed.is_empty() {
        warnings.insert(format!("table_routed_skipped:{skipped}"));
        return Ok(());
    }
    artifact.markdown =
        splice_tables_at_reading_positions(&artifact.markdown, plan.page_height, &routed);
    warnings.insert(format!("table_routed:{}", routed.len()));
    if skipped > 0 {
        warnings.insert(format!("table_routed_skipped:{skipped}"));
    }
    if retried > 0 {
        warnings.insert(format!("table_routed_retried:{retried}"));
    }
    Ok(())
}

fn format_table_fragment(page: u32, ordinal: usize, bbox: [u32; 4], html: &str) -> String {
    format!(
        "<!-- ocrx:table-routing page={page} ordinal={ordinal} bbox={x0},{y0},{x1},{y1} -->\n{html}",
        x0 = bbox[0],
        y0 = bbox[1],
        x1 = bbox[2],
        y1 = bbox[3],
    )
}

/// v2 formula assembly: decode planned display formulas and replace the
/// page markdown's `$$…$$` blocks BY ORDINAL (the k-th detected region ↔
/// the k-th emitted block, the `pair_class` precedent). The page is
/// touched only when the counts line up — a mismatch (or unbalanced
/// delimiters) leaves the model's own output untouched, so the arm is
/// upside-only.
fn apply_formula_replacements<D>(
    plan: &PageRoutingPlan,
    artifact: &mut PageArtifactResult,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
) -> std::io::Result<()>
where
    D: RoutedRegionDecoder + ?Sized,
{
    if plan.formulas.is_empty() {
        return Ok(());
    }
    let mut latexs = Vec::with_capacity(plan.formulas.len());
    let mut skipped = 0usize;
    for (ordinal, region) in plan.formulas.iter().enumerate() {
        let output = decoder.decode_formula(ordinal, &region.crop)?;
        let latex = output.raw.trim().to_owned();
        if latex.is_empty() {
            skipped += 1;
            continue;
        }
        latexs.push(latex);
    }
    if latexs.is_empty() {
        warnings.insert(format!("formula_routed_skipped:{skipped}"));
        return Ok(());
    }
    match replace_display_formula_blocks(&artifact.markdown, &latexs) {
        Some(replaced) => {
            artifact.markdown = replaced;
            warnings.insert(format!("formula_routed:{}", latexs.len()));
            if skipped > 0 {
                warnings.insert(format!("formula_routed_skipped:{skipped}"));
            }
        }
        None => {
            // Count mismatch: the model emitted a different number of
            // `$$…$$` blocks than the detector found regions — replacing by
            // ordinal would be a guess. Leave the page untouched.
            warnings.insert(format!("formula_routed_skipped:{}", plan.formulas.len()));
        }
    }
    Ok(())
}

/// Replaces the content of the markdown's `$$…$$` blocks in order with the
/// given LaTeX bodies. `None` = unbalanced delimiters or a block count
/// mismatch (caller leaves the page untouched).
#[must_use]
pub fn replace_display_formula_blocks(markdown: &str, latexs: &[String]) -> Option<String> {
    let delimiters: Vec<usize> = markdown
        .match_indices("$$")
        .map(|(position, _)| position)
        .collect();
    if delimiters.len() % 2 != 0 {
        return None;
    }
    let block_count = delimiters.len() / 2;
    if block_count != latexs.len() {
        return None;
    }
    if block_count == 0 {
        return None;
    }
    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0usize;
    for (block_index, pair) in delimiters.chunks(2).enumerate() {
        let (open, close) = (pair[0], pair[1]);
        out.push_str(&markdown[cursor..open]);
        out.push_str("$$\n");
        out.push_str(latexs[block_index].trim());
        out.push_str("\n$$");
        cursor = close + 2;
    }
    out.push_str(&markdown[cursor..]);
    Some(out)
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
    let mut insertions: std::collections::BTreeMap<usize, Vec<(bool, &str)>> =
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
        // Insert on the blank-line slot preceding the block start (index 0
        // on a page-top block, where the fragment carries its own trailing
        // blank line instead).
        let at = block_start.saturating_sub(1);
        insertions
            .entry(at)
            .or_default()
            .push((block_start == 0, fragment.as_str()));
    }
    let mut out = String::with_capacity(markdown.len());
    // One past the end carries page-bottom insertions.
    #[allow(clippy::needless_range_loop)]
    for index in 0..=total {
        if let Some(fragments) = insertions.get(&index) {
            for &(page_top, fragment) in fragments {
                out.push_str(fragment);
                out.push('\n');
                if page_top {
                    out.push('\n');
                }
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
        assert!(warnings.contains("table_routed:2"));
        assert!(artifact.markdown.contains("<td>a</td>"));
        assert!(
            artifact.markdown.ends_with("body text\n"),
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
    fn formula_blocks_replace_by_ordinal() {
        let markdown = "head\n\n$$\nold-one\n$$\n\nmid\n\n$$old-two$$\n\ntail\n";
        let replaced = replace_display_formula_blocks(
            markdown,
            &["E = mc^2".to_owned(), "\\int_0^1 x\\,dx".to_owned()],
        )
        .expect("counts match");
        assert!(replaced.contains("$$\nE = mc^2\n$$"), "{}", replaced);
        assert!(
            replaced.contains("$$\n\\int_0^1 x\\,dx\n$$"),
            "{}",
            replaced
        );
        assert!(replaced.starts_with("head\n\n") && replaced.ends_with("\n\ntail\n"));
        assert!(!replaced.contains("old-one") && !replaced.contains("old-two"));
    }

    #[test]
    fn formula_replace_rejects_count_mismatch_and_unbalanced() {
        let markdown = "$$\na\n$$\n\n$$\nb\n$$\n";
        assert!(replace_display_formula_blocks(markdown, &["x".to_owned()]).is_none());
        assert!(
            replace_display_formula_blocks(
                markdown,
                &["x".to_owned(), "y".to_owned(), "z".to_owned()]
            )
            .is_none()
        );
        let unbalanced = "$$\na\n$$\n\n$$\n";
        assert!(replace_display_formula_blocks(unbalanced, &["x".to_owned()]).is_none());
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
        assert_eq!(plan.formulas.len(), 1);
        assert_eq!(plan.titles.len(), 2);
        assert_eq!(plan.titles[0].level, 1, "doc title sorts first by y");
        assert_eq!(plan.titles[1].level, 2);
        assert_eq!(plan.white_out_boxes().len(), 2, "only tables white-out");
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
            };
            decoder.decode_title(2, &crop).expect("decode succeeds")
        };
        assert_eq!(text, "Annual Report 2024");
        let captured = session.captured.borrow();
        assert_eq!(captured.len(), 1, "no retry channel for titles");
        assert_eq!(captured[0].images[0].id, "page-5-title-2");
        assert!(captured[0].retry_sampling.is_none());
    }
}
