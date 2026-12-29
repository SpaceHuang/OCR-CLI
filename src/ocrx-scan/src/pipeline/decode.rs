//! The decode stage: one page's tasks become requests — the crop pixels
//! (plan D-11) under the task's prompt — submitted in page-local batches
//! (plan D-4), with the frozen repetition/empty-output retry the routed
//! region decoders already keep (plan D-7), and turned into the page's
//! blocks. Every decode fact the stage learns lands in the page's region
//! audit (`page-NNNN.region-audit.json`), the G2 locating tool's input.

use ocrx_inference_api::{
    FinishReason, GenerationParams, ImageInput, InferenceError, InferenceSession, RepetitionGuard,
    RetrySampling, TaskRequest, TaskResponse,
};
use ocrx_primitives::{CancellationToken, GenerationProgress};
use serde::Serialize;

use super::assemble::{assemble_page, block_markdown};
use super::labels::LabelPolicy;
use super::plan::{PagePlan, RegionTask, batch_ranges};
use crate::ocr::table_routing::frozen_retry_sampling;
use crate::state::RenderedPage;

/// Schema version of the region audit file.
const AUDIT_SCHEMA_VERSION: u32 = 1;

/// Name of a page's region audit.
#[must_use]
pub fn region_audit_name(page: u32) -> String {
    format!("page-{page:04}.region-audit.json")
}

/// One region's decode outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRegion {
    /// The model's text for the region (think blocks stripped by the
    /// adapter); empty when the decode failed.
    pub text: String,
    /// `None` when the decode failed before the model answered.
    pub finish: Option<FinishReason>,
    /// The frozen sampling retry fired: the first decode hit a repetition
    /// loop, came back empty, or (a table) would not convert.
    pub retried: bool,
    /// Tokens generated for the region (the runtime's own per-slot count).
    pub output_tokens: u64,
    pub think_blocks_stripped: u32,
    /// Characters of the region's text.
    pub chars: usize,
    /// Backend failure of the region's decode — the block stays empty.
    pub error: Option<String>,
}

/// One page's decoded regions, in plan (reading) order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PageDecode {
    pub regions: Vec<DecodedRegion>,
    /// The markdown block of every region; `None` = no content.
    pub blocks: Vec<Option<String>>,
    /// A region ended on its output cap.
    pub truncated: bool,
    /// A region kept a repetition loop after its retry.
    pub repetition_loop: bool,
    pub think_blocks_stripped: u32,
    /// Page warnings: `region_retried:<n>`, `region_failed:<n>`,
    /// `region_empty:<n>`, `region_window_fallback:<n>` (zero counts are
    /// omitted).
    pub warnings: Vec<String>,
}

impl PageDecode {
    /// The page's markdown: the blocks in reading order.
    #[must_use]
    pub fn markdown(&self) -> String {
        assemble_page(self.blocks.clone())
    }
}

/// The RGB8 pixels of a task's crop: rows `[top, bottom)` × columns
/// `[left, right)` of the page (the rectangle [`super::plan::plan_page`]
/// computed, D-11). `None` when the rectangle lies outside the page.
#[must_use]
pub fn crop_pixels(image: &RenderedPage, crop: [u32; 4]) -> Option<Vec<u8>> {
    let [left, top, right, bottom] = crop;
    if left >= right || top >= bottom || right > image.width || bottom > image.height {
        return None;
    }
    let stride = image.width as usize * 3;
    let row_len = (right - left) as usize * 3;
    let mut rgb8 = Vec::with_capacity((bottom - top) as usize * row_len);
    for row in top..bottom {
        let start = row as usize * stride + left as usize * 3;
        rgb8.extend_from_slice(&image.rgb8[start..start + row_len]);
    }
    Some(rgb8)
}

/// Builds one region's request: the crop under the task's prompt, the
/// task's output cap, greedy, under the profile's repetition guard — plus
/// the frozen sampling chain when `sampling` is set (the retry).
///
/// # Errors
///
/// [`InferenceError::InvalidTask`] when the crop lies outside the page or
/// the task's prompt/cap fails request validation.
fn build_request(
    task: &RegionTask,
    image: &RenderedPage,
    page: u32,
    sampling: Option<RetrySampling>,
    retry: bool,
    guard: RepetitionGuard,
) -> Result<TaskRequest, InferenceError> {
    let id = if retry {
        format!("page-{page}-r{}-retry", task.region)
    } else {
        format!("page-{page}-r{}", task.region)
    };
    // Phase 4 (D-6, appendix C.14): a merged task decodes ONE stitched
    // image — the member crops stacked vertically on a white canvas with
    // the official per-step alignments (the port of `merge_images`).
    let (width, height, rgb8) = if task.merged.is_empty() {
        let [left, top, right, bottom] = task.crop;
        let rgb8 = crop_pixels(image, task.crop).ok_or_else(|| {
            InferenceError::InvalidTask(format!(
                "crop {:?} lies outside the {}x{} page",
                task.crop, image.width, image.height
            ))
        })?;
        (right - left, bottom - top, rgb8)
    } else {
        let crops: Vec<(u32, u32, Vec<u8>)> = task
            .merged
            .iter()
            .map(|member| {
                let [left, top, right, bottom] = member.crop;
                let rgb8 = crop_pixels(image, member.crop).ok_or_else(|| {
                    InferenceError::InvalidTask(format!(
                        "merged member crop {:?} lies outside the {}x{} page",
                        member.crop, image.width, image.height
                    ))
                })?;
                Ok((right - left, bottom - top, rgb8))
            })
            .collect::<Result<Vec<_>, _>>()?;
        crate::pipeline::merge::stitch(&task.merged, &crops)
            .ok_or_else(|| InferenceError::InvalidTask("empty merged task".to_owned()))?
    };
    let image_input = ImageInput::new(id, width, height, rgb8)?;
    let mut request = TaskRequest::new(
        task.prompt.clone(),
        vec![image_input],
        GenerationParams {
            max_output_tokens: task.max_output_tokens,
            temperature_milli: 0,
            thinking: false,
        },
    )?
    .with_repetition_guard(guard);
    if let Some(sampling) = sampling {
        request = request.with_retry_sampling(sampling);
    }
    Ok(request)
}

/// The retry trigger (plan D-7, the routed decoders' rule): the runtime
/// flagged a repetition loop, or the output carries no content the
/// assembler can use — empty text, or a table that converts to nothing.
fn is_degenerate(task: &RegionTask, response: &TaskResponse, policy: &LabelPolicy) -> bool {
    response.finish_reason == FinishReason::RepetitionLoop
        || block_markdown(task, &response.text, policy).is_none()
}

/// Decodes the regions of one page through the session.
pub struct RegionDecoder<'a> {
    session: &'a mut dyn InferenceSession,
    page: u32,
    /// Tasks per `submit_window` (plan D-4); `1` submits each task on its
    /// own, numerically identical to single-stream decoding.
    depth: u32,
    /// The profile's repetition guard for every request of the page (the
    /// retry included).
    guard: RepetitionGuard,
}

impl<'a> RegionDecoder<'a> {
    #[must_use]
    pub fn new(
        session: &'a mut dyn InferenceSession,
        page: u32,
        depth: u32,
        guard: RepetitionGuard,
    ) -> Self {
        Self {
            session,
            page,
            depth: depth.max(1),
            guard,
        }
    }

    /// Greedy pass in page-local batches (a batch-level `WindowFailed`
    /// resubmits the batch one task at a time), then one frozen-sampling
    /// retry per degenerate region. A cancellation stops the page wherever
    /// it is: the undecided regions come back as failed (`cancelled`), and
    /// the caller commits nothing.
    pub fn decode(
        &mut self,
        plan: &PagePlan,
        image: &RenderedPage,
        policy: &LabelPolicy,
        cancellation: &CancellationToken,
        progress: &mut dyn FnMut(GenerationProgress),
    ) -> PageDecode {
        let tasks = &plan.tasks;
        let mut responses: Vec<Option<TaskResponse>> = vec![None; tasks.len()];
        let mut errors: Vec<Option<String>> = vec![None; tasks.len()];
        let mut retried = vec![false; tasks.len()];
        let mut window_fallbacks = 0_usize;

        for range in batch_ranges(tasks.len(), self.depth) {
            if cancellation.is_cancelled() {
                break;
            }
            let mut built = Vec::new();
            for index in range.clone() {
                match build_request(&tasks[index], image, self.page, None, false, self.guard) {
                    Ok(request) => built.push((index, request)),
                    Err(error) => errors[index] = Some(error.to_string()),
                }
            }
            if built.is_empty() {
                continue;
            }
            if built.len() == 1 || self.depth <= 1 {
                for (index, request) in built {
                    self.submit_one(
                        index,
                        request,
                        &mut responses,
                        &mut errors,
                        cancellation,
                        progress,
                    );
                }
                continue;
            }
            let indexes: Vec<usize> = built.iter().map(|(index, _)| *index).collect();
            let requests = built.into_iter().map(|(_, request)| request).collect();
            let results =
                self.session
                    .submit_window(requests, cancellation, &mut |_slot, event| progress(event));
            let mut depth1 = false;
            for (slot, result) in results.into_iter().enumerate() {
                let index = indexes[slot];
                match result {
                    Ok(response) => responses[index] = Some(response),
                    Err(InferenceError::WindowFailed(_)) => depth1 = true,
                    Err(error) => errors[index] = Some(error.to_string()),
                }
            }
            if depth1 {
                window_fallbacks += 1;
                for index in indexes {
                    if responses[index].is_some() || errors[index].is_some() {
                        continue;
                    }
                    if cancellation.is_cancelled() {
                        break;
                    }
                    match build_request(&tasks[index], image, self.page, None, false, self.guard) {
                        Ok(request) => self.submit_one(
                            index,
                            request,
                            &mut responses,
                            &mut errors,
                            cancellation,
                            progress,
                        ),
                        Err(error) => errors[index] = Some(error.to_string()),
                    }
                }
            }
        }

        // The retry pass: serial, one frozen-sampling request per
        // degenerate region; the retry wins when it yields content.
        for (index, task) in tasks.iter().enumerate() {
            let Some(first) = responses[index].take() else {
                continue;
            };
            if !is_degenerate(task, &first, policy) || cancellation.is_cancelled() {
                responses[index] = Some(first);
                continue;
            }
            retried[index] = true;
            let retry = build_request(
                task,
                image,
                self.page,
                Some(frozen_retry_sampling()),
                true,
                self.guard,
            )
            .and_then(|request| self.session.submit(request, cancellation, progress));
            let chosen = match retry {
                Ok(second) if block_markdown(task, &second.text, policy).is_some() => second,
                _ => first,
            };
            responses[index] = Some(chosen);
        }

        let mut decode = PageDecode::default();
        let mut retried_count = 0_usize;
        let mut failed = 0_usize;
        let mut empty = 0_usize;
        for (index, task) in tasks.iter().enumerate() {
            let was_retried = retried[index];
            match responses[index].take() {
                Some(response) => {
                    if was_retried {
                        retried_count += 1;
                    }
                    decode.truncated |= response.finish_reason == FinishReason::MaxTokens;
                    decode.repetition_loop |=
                        response.finish_reason == FinishReason::RepetitionLoop;
                    decode.think_blocks_stripped += response.think_blocks_stripped;
                    let text = response.text;
                    let block = block_markdown(task, &text, policy);
                    if block.is_none() {
                        empty += 1;
                    }
                    decode.regions.push(DecodedRegion {
                        chars: text.chars().count(),
                        text,
                        finish: Some(response.finish_reason),
                        retried: was_retried,
                        output_tokens: response.usage.output_tokens,
                        think_blocks_stripped: response.think_blocks_stripped,
                        error: None,
                    });
                    decode.blocks.push(block);
                }
                None => {
                    failed += 1;
                    decode.regions.push(DecodedRegion {
                        chars: 0,
                        text: String::new(),
                        finish: None,
                        retried: false,
                        output_tokens: 0,
                        think_blocks_stripped: 0,
                        error: Some(
                            errors[index]
                                .clone()
                                .unwrap_or_else(|| "cancelled".to_owned()),
                        ),
                    });
                    decode.blocks.push(None);
                }
            }
        }
        for (name, count) in [
            ("region_retried", retried_count),
            ("region_failed", failed),
            ("region_empty", empty),
            ("region_window_fallback", window_fallbacks),
        ] {
            if count > 0 {
                decode.warnings.push(format!("{name}:{count}"));
            }
        }
        decode
    }

    fn submit_one(
        &mut self,
        index: usize,
        request: TaskRequest,
        responses: &mut [Option<TaskResponse>],
        errors: &mut [Option<String>],
        cancellation: &CancellationToken,
        progress: &mut dyn FnMut(GenerationProgress),
    ) {
        match self.session.submit(request, cancellation, progress) {
            Ok(response) => responses[index] = Some(response),
            Err(error) => errors[index] = Some(error.to_string()),
        }
    }
}

/// One decoded (or failed) region in the audit file.
#[derive(Serialize)]
struct RegionAuditEntry {
    /// Position among the page's decoded tasks.
    index: usize,
    /// Reading-order rank: the index into the structure stage's region
    /// list.
    rank: usize,
    class_id: usize,
    label: &'static str,
    score: f32,
    /// Exact quad in page pixels, hull-ordered.
    quad: [[f64; 2]; 4],
    /// Axis-aligned box of the quad: `[x0, y0, x1, y1]`, exact.
    bbox: [f64; 4],
    /// Crop rectangle: `[left, top, right, bottom]`, the D-11 pixel rule.
    crop: [u32; 4],
    /// Crop size in pixels: `[width, height]` — the image the runtime
    /// resamples into its token grid.
    crop_size: [u32; 2],
    kind: &'static str,
    title_level: Option<u8>,
    retried: bool,
    finish: &'static str,
    output_tokens: u64,
    chars: usize,
    /// `false` when the region produced no block (an empty output, an
    /// unconvertible table, or a failed decode).
    has_block: bool,
    /// Phase 4 (D-6): when this task merges adjacent text regions, the
    /// number of folded members (absent = a single region).
    #[serde(skip_serializing_if = "Option::is_none")]
    merged_members: Option<u32>,
    error: Option<String>,
}

/// One region the planner skipped, in the audit file.
#[derive(Serialize)]
struct SkippedAuditEntry {
    rank: usize,
    class_id: usize,
    label: &'static str,
    score: f32,
    reason: &'static str,
}

/// The region audit of one page.
#[derive(Serialize)]
struct RegionAudit {
    schema_version: u32,
    page: u32,
    pipeline: &'static str,
    width: u32,
    height: u32,
    batch_depth: u32,
    /// The runtime's image token budget `[min, max]` when the page
    /// pipeline declared one. The grid the runtime picks for a crop is its
    /// own (smart-resize under this budget) and is not reported back; the
    /// crop size is the record to compare crops by.
    image_budget: Option<[u32; 2]>,
    regions: Vec<RegionAuditEntry>,
    skipped: Vec<SkippedAuditEntry>,
}

fn label_of(class_id: usize) -> &'static str {
    ocrx_layout::LABELS
        .get(class_id)
        .copied()
        .unwrap_or("unknown")
}

/// The page's region audit as JSON: every task with its class, box, crop,
/// kind and decode facts (finish reason, output tokens, retry), and the
/// regions the planner skipped. `regions` is the structure stage's output
/// the plan was made from (the tasks address it by rank).
///
/// # Panics
///
/// Never: the audit serializes to a string map of plain values.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn audit_json(
    page: u32,
    width: u32,
    height: u32,
    depth: u32,
    image_budget: Option<[u32; 2]>,
    regions: &[ocrx_layout::postprocess::Region],
    plan: &PagePlan,
    decoded: &PageDecode,
) -> String {
    let source = |rank: usize| regions.get(rank);
    let region_entries = plan
        .tasks
        .iter()
        .zip(&decoded.regions)
        .enumerate()
        .map(|(index, (task, region))| {
            let quad = source(task.region).map_or(task_quad_fallback(), |region| region.quad);
            let [left, top, right, bottom] = task.crop;
            RegionAuditEntry {
                index,
                rank: task.region,
                class_id: task.class_id,
                label: label_of(task.class_id),
                score: source(task.region).map_or(0.0, |region| region.score),
                quad,
                bbox: ocrx_layout::postprocess::aabb(&quad),
                crop: task.crop,
                crop_size: [right - left, bottom - top],
                kind: task.kind.as_str(),
                title_level: task.title_level,
                retried: region.retried,
                finish: region.finish.map_or("failed", FinishReason::as_str),
                output_tokens: region.output_tokens,
                chars: region.chars,
                has_block: decoded.blocks.get(index).is_some_and(Option::is_some),
                merged_members: (!task.merged.is_empty())
                    .then(|| u32::try_from(task.merged.len()).unwrap_or(u32::MAX)),
                error: region.error.clone(),
            }
        })
        .collect();
    let skipped = plan
        .skipped
        .iter()
        .map(|entry| SkippedAuditEntry {
            rank: entry.region,
            class_id: entry.class_id,
            label: label_of(entry.class_id),
            score: source(entry.region).map_or(0.0, |region| region.score),
            reason: match entry.reason {
                super::plan::SkipReason::NotDecoded => "not_decoded",
                super::plan::SkipReason::CropTooSmall => "crop_too_small",
            },
        })
        .collect();
    let audit = RegionAudit {
        schema_version: AUDIT_SCHEMA_VERSION,
        page,
        pipeline: super::PAGE_PIPELINE_VERSION,
        width,
        height,
        batch_depth: depth.max(1),
        image_budget,
        regions: region_entries,
        skipped,
    };
    serde_json::to_string(&audit).expect("the region audit serializes")
}

/// The quad recorded for a task whose source region is out of range — a
/// caller bug; the zero quad makes it visible in the audit.
fn task_quad_fallback() -> [[f64; 2]; 4] {
    [[0.0; 2]; 4]
}

/// The raw model output of every region, for the `page-NNNN.raw` sidecar
/// when the page commits degenerated.
///
/// # Panics
///
/// Never: a string map of plain values.
#[must_use]
pub fn raw_json(plan: &PagePlan, decoded: &PageDecode) -> String {
    let entries: Vec<serde_json::Value> = plan
        .tasks
        .iter()
        .zip(&decoded.regions)
        .map(|(task, region)| {
            serde_json::json!({
                "rank": task.region,
                "class_id": task.class_id,
                "kind": task.kind.as_str(),
                "finish": region.finish.map(FinishReason::as_str),
                "retried": region.retried,
                "output_tokens": region.output_tokens,
                "error": region.error,
                "text": region.text,
            })
        })
        .collect();
    serde_json::to_string(&entries).expect("the raw region outputs serialize")
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::pipeline::plan::{CropRule, SkipReason, plan_page};
    use ocrx_inference_api::{
        CapabilityProfile, DecodeEcho, InferenceIdentity, PageMode, RegionKind, RegionTaskSpec,
        RuntimeTelemetry, StepProfile, TokenUsage,
    };
    use ocrx_layout::postprocess::Region;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    type Answer = Result<(&'static str, FinishReason), InferenceError>;

    /// A session answering by image id and recording every request.
    struct ScriptedSession {
        answers: BTreeMap<String, Answer>,
        requests: RefCell<Vec<TaskRequest>>,
        window_sizes: RefCell<Vec<usize>>,
        /// Image ids of every window that failed as a batch.
        failed_window_ids: RefCell<Vec<String>>,
        /// How many upcoming windows fail as a batch.
        fail_windows: Cell<usize>,
        /// Cancels this token on the first submit.
        cancel_on_submit: Option<CancellationToken>,
    }

    impl ScriptedSession {
        fn new(answers: &[(&str, &'static str, FinishReason)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(id, text, finish)| ((*id).to_owned(), Ok((*text, *finish))))
                    .collect(),
                requests: RefCell::new(Vec::new()),
                window_sizes: RefCell::new(Vec::new()),
                failed_window_ids: RefCell::new(Vec::new()),
                fail_windows: Cell::new(0),
                cancel_on_submit: None,
            }
        }

        fn ids(&self) -> Vec<String> {
            self.requests
                .borrow()
                .iter()
                .map(|request| request.images[0].id.clone())
                .collect()
        }

        fn submit_impl(
            &self,
            request: TaskRequest,
            cancellation: &CancellationToken,
        ) -> Result<TaskResponse, InferenceError> {
            if let Some(token) = &self.cancel_on_submit {
                token.request_cancel();
            }
            let id = request.images[0].id.clone();
            self.requests.borrow_mut().push(request);
            if cancellation.is_cancelled() {
                return Err(InferenceError::Cancelled);
            }
            let answer =
                self.answers.get(&id).cloned().ok_or_else(|| {
                    InferenceError::BackendExecution(format!("no program for {id}"))
                })?;
            answer.map(|(text, finish)| TaskResponse {
                text: text.to_owned(),
                raw_text: text.to_owned(),
                finish_reason: finish,
                usage: TokenUsage {
                    input_tokens: None,
                    output_tokens: u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
                },
                think_blocks_stripped: 0,
                decode_echo: DecodeEcho::default(),
                warnings: Vec::new(),
            })
        }
    }

    impl InferenceSession for ScriptedSession {
        fn identity(&self) -> &InferenceIdentity {
            panic!("the region decoder never reads the session identity")
        }

        fn telemetry(&self) -> RuntimeTelemetry {
            RuntimeTelemetry::default()
        }

        fn step_profile(&self) -> Option<StepProfile> {
            None
        }

        fn submit(
            &mut self,
            request: TaskRequest,
            cancellation: &CancellationToken,
            _progress: &mut dyn FnMut(GenerationProgress),
        ) -> Result<TaskResponse, InferenceError> {
            self.submit_impl(request, cancellation)
        }

        fn submit_window(
            &mut self,
            requests: Vec<TaskRequest>,
            cancellation: &CancellationToken,
            _progress: &mut dyn FnMut(usize, GenerationProgress),
        ) -> Vec<Result<TaskResponse, InferenceError>> {
            self.window_sizes.borrow_mut().push(requests.len());
            if self.fail_windows.get() > 0 {
                self.fail_windows.set(self.fail_windows.get() - 1);
                self.failed_window_ids
                    .borrow_mut()
                    .extend(requests.iter().map(|request| request.images[0].id.clone()));
                return std::iter::repeat_n(
                    Err(InferenceError::WindowFailed("context overflow".to_owned())),
                    requests.len(),
                )
                .collect();
            }
            requests
                .into_iter()
                .map(|request| self.submit_impl(request, cancellation))
                .collect()
        }
    }

    /// A 40×30 page whose pixel `(x, y)` is `[x, y, 7]`.
    fn page() -> RenderedPage {
        let (width, height) = (40_u32, 30_u32);
        let mut rgb8 = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                rgb8.extend_from_slice(&[x as u8, y as u8, 7]);
            }
        }
        RenderedPage::new(width, height, rgb8).unwrap()
    }

    fn quad(x: f64, y: f64, width: f64, height: f64) -> [[f64; 2]; 4] {
        [
            [x, y],
            [x + width, y],
            [x + width, y + height],
            [x, y + height],
        ]
    }

    /// Reading-order regions: text, table, formula, doc title, paragraph
    /// title, text.
    fn regions() -> Vec<Region> {
        let shapes = [
            (22, quad(4.3, 0.5, 10.2, 4.9)),
            (21, quad(0.0, 6.0, 30.0, 6.0)),
            (5, quad(2.0, 13.0, 12.0, 4.0)),
            (6, quad(1.0, 18.0, 20.0, 3.0)),
            (17, quad(1.0, 22.0, 15.0, 3.0)),
            (22, quad(1.0, 26.0, 30.0, 3.5)),
        ];
        shapes
            .iter()
            .enumerate()
            .map(|(rank, &(class_id, shape))| Region {
                candidate: rank,
                class_id,
                score: 0.5 + 0.1 * rank as f32,
                quad: shape,
                rank: rank as u32,
            })
            .collect()
    }

    fn spec(kind: RegionKind, tag: &str, max_output_tokens: u32) -> RegionTaskSpec {
        RegionTaskSpec {
            kind,
            prompt: format!("<|begin_of_sentence|>User: <__media__>{tag}\nAssistant:\n"),
            max_output_tokens,
        }
    }

    fn profile(depth: u32) -> CapabilityProfile {
        CapabilityProfile {
            page_mode: PageMode::RegionNative,
            region_tasks: vec![
                spec(RegionKind::Text, "OCR:", 4096),
                spec(RegionKind::Title, "OCR:", 4096),
                spec(RegionKind::Table, "Table Recognition:", 8192),
                spec(RegionKind::Formula, "Formula Recognition:", 4096),
            ],
            region_batch_depth: depth,
            ..CapabilityProfile::default()
        }
    }

    /// The empty members map: every region decodes alone.
    fn no_members() -> Vec<Vec<crate::pipeline::merge::MergeMember>> {
        Vec::new()
    }

    fn plan() -> PagePlan {
        plan_page(
            &regions(),
            &no_members(),
            &profile(4),
            &LabelPolicy::default(),
            40,
            30,
            CropRule::default(),
        )
    }

    fn default_answers() -> Vec<(&'static str, &'static str, FinishReason)> {
        vec![
            ("page-3-r0", "first para\nsecond line", FinishReason::Eos),
            (
                "page-3-r1",
                "<fcel>a<fcel>b<nl><fcel>1<fcel>2<nl>",
                FinishReason::Eos,
            ),
            ("page-3-r2", r"\[ x^2 \]", FinishReason::Eos),
            ("page-3-r3", "Intro-\nduction", FinishReason::Eos),
            ("page-3-r4", "Methods", FinishReason::Eos),
            ("page-3-r5", "closing", FinishReason::Eos),
        ]
    }

    fn decode_with(
        session: &mut ScriptedSession,
        depth: u32,
        plan: &PagePlan,
        cancellation: &CancellationToken,
    ) -> PageDecode {
        let mut progress_events = 0_usize;
        RegionDecoder::new(session, 3, depth, RepetitionGuard::default()).decode(
            plan,
            &page(),
            &LabelPolicy::default(),
            cancellation,
            &mut |_event| progress_events += 1,
        )
    }

    #[test]
    fn batches_carry_the_crop_pixels_prompts_and_caps() {
        let plan = plan();
        assert_eq!(plan.tasks.len(), 6);
        let mut session = ScriptedSession::new(&default_answers());
        let decoded = decode_with(&mut session, 4, &plan, &CancellationToken::new());
        // D-4: reading-order chunks of the depth; the tail batch is shorter.
        assert_eq!(*session.window_sizes.borrow(), [4, 2]);
        assert_eq!(
            session.ids(),
            [
                "page-3-r0",
                "page-3-r1",
                "page-3-r2",
                "page-3-r3",
                "page-3-r4",
                "page-3-r5"
            ]
        );
        let requests = session.requests.borrow();
        for (request, task) in requests.iter().zip(&plan.tasks) {
            assert_eq!(request.prompt, task.prompt);
            assert_eq!(request.generation.max_output_tokens, task.max_output_tokens);
            assert_eq!(request.generation.temperature_milli, 0);
            assert!(!request.generation.thinking);
            assert!(request.retry_sampling.is_none(), "the first pass is greedy");
            let image = &request.images[0];
            let [left, top, right, bottom] = task.crop;
            assert_eq!((image.width, image.height), (right - left, bottom - top));
            // D-11: floor(x0), floor(y0), ceil(x1 + 1), ceil(y1 + 1).
            assert_eq!(plan.tasks[0].crop, [4, 0, 16, 7]);
            // The crop is the page's exact pixels, row-major from (left, top).
            let first = [image.rgb8[0], image.rgb8[1], image.rgb8[2]];
            assert_eq!(first, [left as u8, top as u8, 7]);
            let last = image.rgb8.len() - 3;
            assert_eq!(
                [image.rgb8[last], image.rgb8[last + 1], image.rgb8[last + 2]],
                [(right - 1) as u8, (bottom - 1) as u8, 7]
            );
        }
        assert!(requests[1].prompt.contains("Table Recognition:"));
        assert_eq!(requests[1].generation.max_output_tokens, 8192);
        assert_eq!(requests[2].generation.max_output_tokens, 4096);
        // Assembly per kind.
        let blocks: Vec<&str> = decoded
            .blocks
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        assert_eq!(
            blocks,
            [
                "first para\nsecond line",
                "<table><tr><td>a</td><td>b</td></tr><tr><td>1</td><td>2</td></tr></table>",
                "$$\nx^2\n$$",
                "# Introduction",
                "## Methods",
                "closing",
            ]
        );
        assert_eq!(
            decoded.markdown(),
            "first para\nsecond line\n\n\
             <table><tr><td>a</td><td>b</td></tr><tr><td>1</td><td>2</td></tr></table>\n\n\
             $$\nx^2\n$$\n\n# Introduction\n\n## Methods\n\nclosing\n"
        );
        assert!(!decoded.truncated);
        assert!(!decoded.repetition_loop);
        assert!(decoded.warnings.is_empty(), "{:?}", decoded.warnings);
        assert_eq!(decoded.regions[0].chars, "first para\nsecond line".len());
        assert!(decoded.regions.iter().all(|region| region.error.is_none()));
        // The audit carries the runtime's per-slot token count (the fake's
        // usage count is its text length), on the window and the serial path.
        assert!(
            decoded
                .regions
                .iter()
                .all(|region| region.output_tokens == region.chars as u64),
            "{:?}",
            decoded.regions
        );
    }

    #[test]
    fn depth_one_submits_every_task_on_its_own() {
        let mut session = ScriptedSession::new(&default_answers());
        let decoded = decode_with(&mut session, 1, &plan(), &CancellationToken::new());
        assert!(session.window_sizes.borrow().is_empty());
        assert_eq!(session.ids().len(), 6);
        assert_eq!(decoded.blocks.iter().flatten().count(), 6);
        assert_eq!(decoded.warnings, Vec::<String>::new());
    }

    #[test]
    fn a_window_failure_resubmits_the_batch_one_task_at_a_time() {
        let mut session = ScriptedSession::new(&default_answers());
        session.fail_windows.set(1);
        let decoded = decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        // The first window failed as a batch and came back one task at a
        // time; the second window succeeded as a window.
        assert_eq!(*session.window_sizes.borrow(), [4, 2]);
        assert_eq!(
            *session.failed_window_ids.borrow(),
            ["page-3-r0", "page-3-r1", "page-3-r2", "page-3-r3"]
        );
        assert_eq!(
            session.ids(),
            [
                "page-3-r0",
                "page-3-r1",
                "page-3-r2",
                "page-3-r3",
                "page-3-r4",
                "page-3-r5"
            ]
        );
        assert_eq!(decoded.warnings, ["region_window_fallback:1"]);
        assert_eq!(decoded.blocks.iter().flatten().count(), 6);
        assert_eq!(
            decoded.markdown(),
            decode_with(
                &mut ScriptedSession::new(&default_answers()),
                4,
                &plan(),
                &CancellationToken::new()
            )
            .markdown()
        );
    }

    #[test]
    fn a_failed_slot_keeps_its_siblings() {
        let mut session = ScriptedSession::new(&default_answers());
        session.answers.insert(
            "page-3-r1".to_owned(),
            Err(InferenceError::BackendExecution("decode boom".to_owned())),
        );
        let decoded = decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        assert_eq!(*session.window_sizes.borrow(), [4, 2]);
        assert_eq!(decoded.warnings, ["region_failed:1"]);
        assert_eq!(decoded.blocks[1], None);
        assert_eq!(decoded.blocks.iter().flatten().count(), 5);
        let failed = &decoded.regions[1];
        assert_eq!(failed.finish, None);
        assert_eq!(
            failed.error.as_deref(),
            Some("backend_execution: decode boom")
        );
        assert!(!failed.retried, "a failed decode is not a degenerate one");
        // The audit carries the error; the raw sidecar too.
        let audit: serde_json::Value = serde_json::from_str(&audit_json(
            3,
            40,
            30,
            4,
            Some([144, 1280]),
            &regions(),
            &plan(),
            &decoded,
        ))
        .unwrap();
        assert_eq!(
            audit["regions"][1]["error"],
            "backend_execution: decode boom"
        );
        assert_eq!(audit["regions"][1]["finish"], "failed");
        assert_eq!(audit["regions"][1]["has_block"], false);
        let raw: serde_json::Value = serde_json::from_str(&raw_json(&plan(), &decoded)).unwrap();
        assert_eq!(raw[1]["error"], "backend_execution: decode boom");
        assert_eq!(raw[1]["text"], "");
    }

    #[test]
    fn degenerate_regions_retry_once_with_the_frozen_sampling() {
        let mut answers = default_answers();
        // r0: empty text → retry recovers.
        answers[0].1 = "";
        answers.push(("page-3-r0-retry", "recovered", FinishReason::Eos));
        // r1: a table that converts to nothing → retry converts.
        answers[1].1 = "<nl>";
        answers.push(("page-3-r1-retry", "<fcel>a<fcel>b<nl>", FinishReason::Eos));
        // r2: a repetition loop → retry answers a formula.
        answers[2].2 = FinishReason::RepetitionLoop;
        answers.push(("page-3-r2-retry", r"\[ y \]", FinishReason::Eos));
        // r3: empty twice → the first (empty) result stays.
        answers[3].1 = "";
        answers.push(("page-3-r3-retry", "  ", FinishReason::Eos));
        let mut session = ScriptedSession::new(&answers);
        let decoded = decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        // The retry pass runs after the greedy pass, serially.
        assert_eq!(
            &session.ids()[6..],
            [
                "page-3-r0-retry",
                "page-3-r1-retry",
                "page-3-r2-retry",
                "page-3-r3-retry"
            ]
        );
        let requests = session.requests.borrow();
        for request in &requests[..6] {
            assert!(request.retry_sampling.is_none());
        }
        for request in &requests[6..] {
            assert_eq!(request.retry_sampling, Some(frozen_retry_sampling()));
            assert!(request.images[0].id.ends_with("-retry"));
        }
        assert_eq!(
            requests[6].prompt, requests[0].prompt,
            "the retry keeps the task prompt"
        );
        assert_eq!(
            requests[6].images[0].rgb8, requests[0].images[0].rgb8,
            "and the crop"
        );
        assert_eq!(requests[6].generation, requests[0].generation);
        drop(requests);
        let blocks: Vec<&str> = decoded
            .blocks
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        // r3 stays empty: the first (empty) output is kept and yields no block.
        assert_eq!(
            blocks,
            [
                "recovered",
                "<table><tr><td>a</td><td>b</td></tr></table>",
                "$$\ny\n$$",
                "## Methods",
                "closing",
            ]
        );
        assert_eq!(decoded.warnings, ["region_retried:4", "region_empty:1"]);
        assert_eq!(
            decoded
                .regions
                .iter()
                .map(|region| region.retried)
                .collect::<Vec<_>>(),
            [true, true, true, true, false, false]
        );
        assert!(!decoded.repetition_loop, "the retry answered the loop");
        assert!(!decoded.truncated);
    }

    #[test]
    fn every_request_carries_the_profiles_repetition_guard() {
        // The frozen early stop by default — on both passes.
        let mut answers = default_answers();
        answers[0].1 = "";
        answers.push(("page-3-r0-retry", "recovered", FinishReason::Eos));
        let mut session = ScriptedSession::new(&answers);
        decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        assert_eq!(session.ids().len(), 7, "six regions and one retry");
        for request in session.requests.borrow().iter() {
            assert_eq!(request.repetition_guard, RepetitionGuard::EarlyStop);
        }
        // A profile that truncates instead: the guard rides the batched pass
        // and the retry alike.
        let mut session = ScriptedSession::new(&answers);
        let decoded = RegionDecoder::new(&mut session, 3, 4, RepetitionGuard::Truncate).decode(
            &plan(),
            &page(),
            &LabelPolicy::default(),
            &CancellationToken::new(),
            &mut |_| {},
        );
        assert_eq!(decoded.blocks[0].as_deref(), Some("recovered"));
        assert_eq!(session.ids().len(), 7);
        for request in session.requests.borrow().iter() {
            assert_eq!(request.repetition_guard, RepetitionGuard::Truncate);
        }
    }

    #[test]
    fn a_retry_that_yields_nothing_keeps_the_first_output() {
        let mut answers = default_answers();
        // A loop with text: the retry loops too — the first text stays.
        answers[5].2 = FinishReason::RepetitionLoop;
        answers.push(("page-3-r5-retry", "", FinishReason::Eos));
        // A failing retry keeps the first output as well.
        answers[0].1 = "";
        answers.push(("page-3-r0-retry", "", FinishReason::Eos));
        let mut session = ScriptedSession::new(&answers);
        let decoded = decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        assert_eq!(decoded.blocks[5].as_deref(), Some("closing"));
        assert_eq!(
            decoded.regions[5].finish,
            Some(FinishReason::RepetitionLoop)
        );
        assert!(decoded.repetition_loop);
        assert_eq!(decoded.blocks[0], None);
        assert_eq!(decoded.warnings, ["region_retried:2", "region_empty:1"]);
    }

    #[test]
    fn output_caps_and_loops_mark_the_page_and_the_audit() {
        let mut answers = default_answers();
        answers[0].2 = FinishReason::MaxTokens;
        answers[5].2 = FinishReason::RepetitionLoop;
        answers.push((
            "page-3-r5-retry",
            "closing closing closing",
            FinishReason::RepetitionLoop,
        ));
        let mut session = ScriptedSession::new(&answers);
        let decoded = decode_with(&mut session, 4, &plan(), &CancellationToken::new());
        assert!(decoded.truncated);
        assert!(decoded.repetition_loop);
        let audit: serde_json::Value = serde_json::from_str(&audit_json(
            3,
            40,
            30,
            4,
            Some([144, 1280]),
            &regions(),
            &plan(),
            &decoded,
        ))
        .unwrap();
        assert_eq!(audit["schema_version"], 1);
        assert_eq!(audit["page"], 3);
        assert_eq!(audit["pipeline"], "region-native-v2");
        assert_eq!(audit["width"], 40);
        assert_eq!(audit["height"], 30);
        assert_eq!(audit["batch_depth"], 4);
        assert_eq!(audit["image_budget"], serde_json::json!([144, 1280]));
        let regions = audit["regions"].as_array().unwrap();
        assert_eq!(regions.len(), 6);
        assert_eq!(regions[0]["index"], 0);
        assert_eq!(regions[0]["rank"], 0);
        assert_eq!(regions[0]["class_id"], 22);
        assert_eq!(regions[0]["label"], "text");
        assert_eq!(regions[0]["kind"], "text");
        assert_eq!(regions[0]["crop"], serde_json::json!([4, 0, 16, 7]));
        assert_eq!(regions[0]["crop_size"], serde_json::json!([12, 7]));
        assert_eq!(
            regions[0]["quad"],
            serde_json::json!([[4.3, 0.5], [14.5, 0.5], [14.5, 5.4], [4.3, 5.4]])
        );
        assert_eq!(
            regions[0]["bbox"],
            serde_json::json!([4.3, 0.5, 4.3 + 10.2, 0.5 + 4.9])
        );
        assert_eq!(regions[0]["finish"], "max_tokens");
        assert_eq!(regions[0]["retried"], false);
        assert_eq!(
            regions[0]["output_tokens"],
            "first para\nsecond line".chars().count()
        );
        assert_eq!(regions[0]["has_block"], true);
        assert_eq!(regions[1]["kind"], "table");
        assert_eq!(regions[2]["kind"], "formula");
        // Titles are text tasks with a heading level.
        assert_eq!(regions[3]["kind"], "text");
        assert_eq!(regions[3]["title_level"], 1);
        assert_eq!(regions[4]["kind"], "text");
        assert_eq!(regions[4]["title_level"], 2);
        assert_eq!(regions[0]["title_level"], serde_json::Value::Null);
        assert_eq!(regions[5]["finish"], "repetition_loop");
        assert_eq!(regions[5]["retried"], true);
        assert_eq!(regions[5]["has_block"], true);
        assert_eq!(audit["skipped"], serde_json::json!([]));
    }

    #[test]
    fn the_audit_lists_skipped_regions_and_a_zero_depth_is_serial() {
        let mut source = regions();
        // An image class and a text box squeezed against the page edge join
        // the reading order: neither is decoded.
        source.push(Region {
            candidate: 6,
            class_id: 14,
            score: 0.77,
            quad: quad(0.0, 0.0, 5.0, 5.0),
            rank: 6,
        });
        source.push(Region {
            candidate: 7,
            class_id: 22,
            score: 0.66,
            quad: quad(39.5, 0.5, 0.4, 0.4),
            rank: 7,
        });
        let plan = plan_page(
            &source,
            &no_members(),
            &profile(4),
            &LabelPolicy::default(),
            40,
            30,
            CropRule::default(),
        );
        assert_eq!(plan.tasks.len(), 6);
        assert_eq!(plan.skipped.len(), 2);
        assert_eq!(plan.skipped[0].reason, SkipReason::NotDecoded);
        assert_eq!(plan.skipped[1].reason, SkipReason::CropTooSmall);
        let mut session = ScriptedSession::new(&default_answers());
        let decoded = decode_with(&mut session, 0, &plan, &CancellationToken::new());
        assert!(
            session.window_sizes.borrow().is_empty(),
            "depth 0 is serial"
        );
        let audit: serde_json::Value =
            serde_json::from_str(&audit_json(3, 40, 30, 0, None, &source, &plan, &decoded))
                .unwrap();
        assert_eq!(audit["batch_depth"], 1);
        assert!(audit["image_budget"].is_null());
        let skipped = audit["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 2);
        assert_eq!(skipped[0]["rank"], 6);
        assert_eq!(skipped[0]["label"], "image");
        assert_eq!(skipped[0]["score"], 0.77);
        assert_eq!(skipped[0]["reason"], "not_decoded");
        assert_eq!(skipped[1]["rank"], 7);
        assert_eq!(skipped[1]["label"], "text");
        assert_eq!(skipped[1]["score"], 0.66);
        assert_eq!(skipped[1]["reason"], "crop_too_small");
        // The audit's boxes are the structure stage's, by rank.
        let entries = audit["regions"].as_array().unwrap();
        assert_eq!(entries[2]["rank"], 2);
        assert_eq!(entries[2]["score"], 0.7);
        assert_eq!(entries[2]["quad"][0], serde_json::json!([2.0, 13.0]));
        assert_eq!(entries[2]["quad"][2], serde_json::json!([14.0, 17.0]));
        assert_eq!(entries[2]["crop"], serde_json::json!([2, 13, 15, 18]));
        assert_eq!(entries[2]["crop_size"], serde_json::json!([13, 5]));
    }

    #[test]
    fn crop_pixels_follow_the_half_open_rectangle() {
        let page = page();
        assert_eq!(
            crop_pixels(&page, [0, 0, 40, 30]).unwrap().len(),
            40 * 30 * 3
        );
        let crop = crop_pixels(&page, [4, 5, 6, 7]).unwrap();
        assert_eq!(crop.len(), 2 * 2 * 3);
        assert_eq!(crop, [4, 5, 7, 5, 5, 7, 4, 6, 7, 5, 6, 7]);
        assert!(crop_pixels(&page, [39, 0, 41, 3]).is_none());
        assert!(crop_pixels(&page, [5, 5, 5, 9]).is_none());
        assert!(crop_pixels(&page, [0, 29, 3, 31]).is_none());
    }

    #[test]
    fn cancellation_stops_the_page_without_further_requests() {
        let token = CancellationToken::new();
        let mut session = ScriptedSession::new(&default_answers());
        session.cancel_on_submit = Some(token.clone());
        let decoded = decode_with(&mut session, 1, &plan(), &token);
        assert!(token.is_cancelled());
        assert_eq!(session.ids().len(), 1, "the first submit cancels the run");
        assert_eq!(decoded.blocks.iter().flatten().count(), 0);
        assert!(
            decoded
                .regions
                .iter()
                .all(|region| region.error.as_deref() == Some("cancelled"))
        );
        assert_eq!(decoded.warnings, ["region_failed:6"]);
    }
}
