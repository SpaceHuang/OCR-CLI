//! Region-native page loop tests (plan P1-4): a scripted layout source, a
//! session answering by image id and a fake renderer prove the loop's
//! contract — per-page structure → plan → batched decodes → assembly →
//! commit with the region audit, the empty-plan fallback to the whole-page
//! path (D-9), per-page failure isolation, and zero commits after a
//! cancellation.

#![cfg(test)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ocrx_inference_api::{
    CapabilityProfile, DecodeEcho, FinishReason, InferenceError, InferenceIdentity,
    InferenceSession, PageMode, RegionTaskSpec, TaskRequest, TaskResponse, TokenUsage,
};
use ocrx_output::{CheckpointFile, PagePipelineIdentity, ScanCompatibility};
use ocrx_primitives::{CancellationToken, GenerationProgress};

use ocrx_output::commit_profile::CommitRecorder;

use crate::app::RereadArms;
use crate::pipeline::{LabelPolicy, LayoutSource};
use crate::state::{PageDiagnostic, RenderedPage};
use crate::test_support::ocr_compatibility;
use crate::window::{PageRenderer, WindowConfig, run_pages_region_native};
use ocrx_layout::postprocess::Region;

/// A page's pixels: 64×64, every pixel `[9, 9, 9]`.
const PAGE: u32 = 64;

fn quad(x: f64, y: f64, width: f64, height: f64) -> [[f64; 2]; 4] {
    [
        [x, y],
        [x + width, y],
        [x + width, y + height],
        [x, y + height],
    ]
}

fn region(rank: usize, class_id: usize, x: f64, y: f64, width: f64, height: f64) -> Region {
    Region {
        candidate: rank,
        class_id,
        score: 0.9,
        quad: quad(x, y, width, height),
        rank: rank as u32,
    }
}

/// Page 1 in reading order: text, table, paragraph title.
fn page_one_regions() -> Vec<Region> {
    vec![
        region(0, 22, 2.0, 2.0, 40.0, 20.0),
        region(1, 21, 2.0, 30.0, 60.0, 30.0),
        region(2, 17, 40.0, 2.0, 20.0, 20.0),
    ]
}

/// The structure stage, scripted per page.
struct ScriptedLayout {
    pages: BTreeMap<u32, Vec<Region>>,
    fail_pages: Vec<u32>,
    calls: RefCell<Vec<(u32, u32, u32, usize)>>,
}

impl LayoutSource for ScriptedLayout {
    fn detect_regions(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> std::io::Result<Vec<Region>> {
        // The fake renderer encodes `page - 1` in the first pixel.
        let page = u32::from(rgb8[0]) + 1;
        self.calls
            .borrow_mut()
            .push((page, width, height, rgb8.len()));
        if self.fail_pages.contains(&page) {
            return Err(std::io::Error::other("layout session failed"));
        }
        Ok(self.pages.get(&page).cloned().unwrap_or_default())
    }
}

/// The session, answering by image id (`page-N` for the whole-page
/// fallback, `page-N-rK` for regions) and recording every request.
struct ScriptedSession {
    answers: BTreeMap<String, Result<(&'static str, FinishReason), InferenceError>>,
    requests: RefCell<Vec<TaskRequest>>,
    windows: RefCell<Vec<Vec<String>>>,
    /// Cancels the token on the first request for this image id.
    cancel_on: Option<(String, CancellationToken)>,
    /// Read by the whole-page fallback (its window depth).
    identity: InferenceIdentity,
}

impl ScriptedSession {
    fn new(answers: &[(&str, &'static str, FinishReason)]) -> Self {
        Self {
            answers: answers
                .iter()
                .map(|(id, text, finish)| ((*id).to_owned(), Ok((*text, *finish))))
                .collect(),
            requests: RefCell::new(Vec::new()),
            windows: RefCell::new(Vec::new()),
            cancel_on: None,
            identity: crate::test_support::identity(),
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
        let id = request.images[0].id.clone();
        self.requests.borrow_mut().push(request);
        if let Some((trigger, token)) = &self.cancel_on
            && trigger == &id
        {
            token.request_cancel();
        }
        if cancellation.is_cancelled() {
            return Err(InferenceError::Cancelled);
        }
        let answer = self
            .answers
            .get(&id)
            .cloned()
            .ok_or_else(|| InferenceError::BackendExecution(format!("no program for {id}")))?;
        answer.map(|(text, finish)| TaskResponse {
            text: text.to_owned(),
            raw_text: text.to_owned(),
            finish_reason: finish,
            usage: TokenUsage::default(),
            think_blocks_stripped: 0,
            decode_echo: DecodeEcho::default(),
            warnings: Vec::new(),
        })
    }
}

impl InferenceSession for ScriptedSession {
    fn identity(&self) -> &InferenceIdentity {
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
        self.windows.borrow_mut().push(
            requests
                .iter()
                .map(|request| request.images[0].id.clone())
                .collect(),
        );
        requests
            .into_iter()
            .map(|request| self.submit_impl(request, cancellation))
            .collect()
    }
}

/// Renders 64×64 pages whose first pixel carries `page - 1`; fails the
/// configured pages.
struct FakeRenderer {
    fail_pages: Vec<u32>,
    renders: RefCell<Vec<u32>>,
}

impl PageRenderer for FakeRenderer {
    fn preflight(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn render(&mut self, page: u32) -> std::io::Result<RenderedPage> {
        self.renders.borrow_mut().push(page);
        if self.fail_pages.contains(&page) {
            return Err(std::io::Error::other("render boom"));
        }
        let mut rgb8 = vec![9_u8; (PAGE * PAGE * 3) as usize];
        rgb8[0] = u8::try_from(page - 1).unwrap_or(u8::MAX);
        RenderedPage::new(PAGE, PAGE, rgb8)
    }
}

fn pipeline_identity() -> PagePipelineIdentity {
    PagePipelineIdentity {
        version: "region-native-v3".to_owned(),
        image_min_tokens: 144,
        image_max_tokens: 1280,
        image_placement: "in_prompt".to_owned(),
        batch_depth: 2,
        layout_model_id: "PP-DocLayoutV4_onnx".to_owned(),
        layout_assets_sha256: "abc".to_owned(),
        layout_merge_blocks: false,
        layout_crop_rule: "official".to_owned(),
        layout_postprocess_sha256: "postprocess-sha".to_owned(),
    }
}

fn compatibility() -> ScanCompatibility {
    let mut compatibility = ocr_compatibility();
    if let Some(ocr) = compatibility.ocr.as_mut() {
        ocr.page_pipeline = Some(pipeline_identity());
    }
    compatibility
}

fn config(compatibility: &ScanCompatibility) -> WindowConfig<'_> {
    let adapter =
        ocrx_inference_api::AdapterId::new("ovisocr2").expect("built-in adapter is valid");
    WindowConfig {
        compatibility,
        structure_identity_slot: None,
        resume: false,
        keep_pages: false,
        column_split_enabled: true,
        max_output_tokens: 16_384,
        prompt: crate::ocr::prompt::pack_for_adapter(&adapter).prompt,
        boundary_samples_out: None,
        ladder: crate::ladder_for_adapter(&adapter),
        base_image_tokens: 1024,
    }
}

fn profile() -> CapabilityProfile {
    fn spec(kind: ocrx_inference_api::RegionKind, tag: &str) -> RegionTaskSpec {
        RegionTaskSpec {
            kind,
            prompt: format!("<|begin_of_sentence|>User: <__media__>{tag}\nAssistant:\n"),
            max_output_tokens: 4096,
        }
    }
    CapabilityProfile {
        page_mode: PageMode::RegionNative,
        region_tasks: vec![
            spec(ocrx_inference_api::RegionKind::Text, "OCR:"),
            spec(ocrx_inference_api::RegionKind::Table, "Table Recognition:"),
            spec(
                ocrx_inference_api::RegionKind::Formula,
                "Formula Recognition:",
            ),
        ],
        region_batch_depth: 2,
        ..CapabilityProfile::default()
    }
}

fn arms(config: &WindowConfig<'_>) -> RereadArms<'static> {
    RereadArms {
        provider: None,
        vlm_armed: false,
        structure: None,
        table_routing: None,
        region_prompts: crate::ocr::table_routing::RegionPrompts::tagless(config.prompt),
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("ocrx-region-native-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn read_page_markdown(root: &Path, page: u32) -> String {
    std::fs::read_to_string(root.join(format!("page-{page:04}.md"))).unwrap()
}

fn checkpoint(root: &Path, page: u32) -> ocrx_output::V6Checkpoint {
    let file = ocrx_output::read_any(root.join(format!("page-{page:04}.checkpoint"))).unwrap();
    let CheckpointFile::V6(checkpoint) = file else {
        panic!("expected a v6 checkpoint");
    };
    checkpoint
}

fn diagnostic(diagnostics: &[PageDiagnostic], page: u32) -> &PageDiagnostic {
    diagnostics
        .iter()
        .find(|entry| entry.page == page)
        .unwrap_or_else(|| panic!("no diagnostic for page {page}"))
}

fn default_answers() -> Vec<(&'static str, &'static str, FinishReason)> {
    vec![
        ("page-1-r0", "para one\nsecond line", FinishReason::Eos),
        (
            "page-1-r1",
            "<fcel>a<fcel>b<nl><fcel>1<fcel>2<nl>",
            FinishReason::Eos,
        ),
        ("page-1-r2", "Sub head", FinishReason::Eos),
        ("page-2-r0", "second page", FinishReason::Eos),
        ("page-3-r0", "third page", FinishReason::Eos),
        ("page-4", "whole page body", FinishReason::Eos),
    ]
}

fn layout() -> ScriptedLayout {
    ScriptedLayout {
        pages: BTreeMap::from([
            (1, page_one_regions()),
            (2, vec![region(0, 22, 2.0, 2.0, 60.0, 60.0)]),
            (3, vec![region(0, 22, 2.0, 2.0, 60.0, 60.0)]),
        ]),
        fail_pages: Vec::new(),
        calls: RefCell::new(Vec::new()),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    session: &mut ScriptedSession,
    layout: &mut ScriptedLayout,
    renderer: &mut FakeRenderer,
    pages: &[u32],
    root: &Path,
    compatibility: &ScanCompatibility,
    cancellation: &CancellationToken,
    merge_blocks: bool,
) -> std::io::Result<crate::state::JobSummary> {
    let config = config(compatibility);
    let mut arms = arms(&config);
    let mut progress_pages = Vec::new();
    let summary = run_pages_region_native(
        session,
        renderer,
        layout,
        pages,
        root,
        &config,
        &profile(),
        &LabelPolicy::default(),
        &CommitRecorder::disabled(),
        cancellation,
        &mut |page, _event| progress_pages.push(page),
        merge_blocks,
        true,
        &mut arms,
    )?;
    assert!(
        progress_pages.is_empty(),
        "the scripted session emits no progress"
    );
    Ok(summary)
}

#[test]
fn region_pages_assemble_commit_and_carry_their_audit() {
    let root = temp_root("assemble");
    let mut session = ScriptedSession::new(&default_answers());
    let mut layout = layout();
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1, 2],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    // Structure ran on every rendered page (64×64 RGB8).
    assert_eq!(*renderer.renders.borrow(), [1, 2]);
    assert_eq!(
        *layout.calls.borrow(),
        [
            (1, PAGE, PAGE, (PAGE * PAGE * 3) as usize),
            (2, PAGE, PAGE, (PAGE * PAGE * 3) as usize)
        ]
    );
    // Page-local batches of the profile's depth: page 1 → [2, 1]; a page
    // with a single task (page 2) submits it on its own, no window.
    assert_eq!(*session.windows.borrow(), [vec!["page-1-r0", "page-1-r1"]]);
    assert_eq!(
        session.ids(),
        ["page-1-r0", "page-1-r1", "page-1-r2", "page-2-r0"]
    );
    // Every region request rides its task's prompt and the crop's pixels
    // (the table at x 2..62, y 30..60: the official truncation keeps the
    // exact quad).
    {
        let requests = session.requests.borrow();
        assert!(requests[0].prompt.contains("OCR:"));
        assert!(requests[1].prompt.contains("Table Recognition:"));
        assert_eq!(
            (requests[1].images[0].width, requests[1].images[0].height),
            (60, 30)
        );
        assert!(requests[2].prompt.contains("OCR:"));
    }
    // Assembly in reading order; titles are text tasks with a level.
    assert_eq!(
        read_page_markdown(&root, 1),
        "para one\nsecond line\n\n\
         <table><tr><td>a</td><td>b</td></tr><tr><td>1</td><td>2</td></tr></table>\n\n\
         ## Sub head\n"
    );
    assert_eq!(read_page_markdown(&root, 2), "second page\n");
    // The page document is the whole-page path's parser output.
    let document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("page-0001.json")).unwrap())
            .unwrap();
    assert_eq!(document["termination"], "eos");
    assert_eq!(document["page_number"], 1);
    let blocks = document["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert_eq!(blocks[1]["type"], "html_table");
    assert!(
        blocks[2]["content"]
            .as_str()
            .unwrap()
            .contains("## Sub head")
    );
    // The audit rides the commit: both pages carry one.
    let audit: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("page-0001.region-audit.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(audit["pipeline"], "region-native-v3");
    assert_eq!(audit["page"], 1);
    assert_eq!(audit["width"], PAGE);
    assert_eq!(audit["batch_depth"], 2);
    assert_eq!(audit["image_budget"], serde_json::json!([144, 1280]));
    assert_eq!(audit["regions"].as_array().unwrap().len(), 3);
    assert_eq!(audit["regions"][1]["kind"], "table");
    // The official truncation rule (the default): `max(0, int(v))` per
    // edge of the quad (2, 30)–(62, 60).
    assert_eq!(
        audit["regions"][1]["crop"],
        serde_json::json!([2, 30, 62, 60])
    );
    assert_eq!(
        audit["regions"][1]["crop_size"],
        serde_json::json!([60, 30])
    );
    assert_eq!(audit["regions"][2]["title_level"], 2);
    assert!(root.join("page-0002.region-audit.json").is_file());
    // Checkpoints carry the page pipeline identity; attempts stay 1; the
    // full-page PNG is gone without --keep-pages; the render audit stays.
    let committed = checkpoint(&root, 1);
    assert_eq!(
        committed.compatibility.ocr.unwrap().page_pipeline,
        Some(pipeline_identity())
    );
    assert_eq!(committed.attempts, 1);
    assert!(!committed.truncated);
    assert!(!committed.degenerated);
    assert!(committed.warnings.is_empty());
    assert!(!root.join("images").join("page-0001.png").exists());
    assert!(root.join("page-0001.render-audit").is_file());
    // Summary: two clean commits, no fallback.
    assert_eq!(
        (
            summary.selected_pages,
            summary.completed_pages,
            summary.failed_pages,
            summary.truncated_pages,
            summary.degenerated_pages,
            summary.cancelled,
        ),
        (2, 2, 0, 0, 0, false)
    );
    assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
    assert_eq!(diagnostic(&summary.diagnostics, 1).stage, "commit");
    assert_eq!(diagnostic(&summary.diagnostics, 2).status, "completed");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_empty_plan_takes_the_whole_page_path_once() {
    let root = temp_root("fallback");
    let mut session = ScriptedSession::new(&default_answers());
    let mut layout = layout();
    // Page 4 has no decodable region — and a stale audit of an earlier run.
    let stale = root.join(crate::pipeline::region_audit_name(4));
    std::fs::write(&stale, b"{\"stale\":true}").unwrap();
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1, 4],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    // Exactly one whole-page request for the fallback page, under the
    // frozen whole-page prompt with the full page image.
    let ids = session.ids();
    assert_eq!(ids, ["page-1-r0", "page-1-r1", "page-1-r2", "page-4"]);
    {
        let requests = session.requests.borrow();
        assert_eq!(requests[3].prompt, config(&compatibility).prompt);
        assert_eq!(requests[3].images[0].width, PAGE);
    }
    // The fallback page's product is the whole-page path's, byte for byte
    // (model text as-is — no trailing newline, unlike assembled pages).
    assert_eq!(read_page_markdown(&root, 4), "whole page body");
    // No audit for a whole-page product — and the stale one is gone.
    assert!(!stale.exists());
    assert_eq!(summary.warnings, ["page_pipeline_fallback:1"]);
    // The fallback page's checkpoint carries the document's region-native
    // identity like every other page of the run.
    let committed = checkpoint(&root, 4);
    assert_eq!(
        committed.compatibility.ocr.unwrap().page_pipeline,
        Some(pipeline_identity())
    );
    assert_eq!(
        (
            summary.selected_pages,
            summary.completed_pages,
            summary.failed_pages
        ),
        (2, 2, 0)
    );
    assert_eq!(diagnostic(&summary.diagnostics, 4).stage, "commit");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_layout_failure_fails_the_page_and_siblings_continue() {
    let root = temp_root("layout-fail");
    let mut session = ScriptedSession::new(&default_answers());
    let mut layout = layout();
    layout.fail_pages.push(2);
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1, 2, 3],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    assert_eq!(*renderer.renders.borrow(), [1, 2, 3]);
    // Page 2 never reached the session.
    assert_eq!(
        session.ids(),
        ["page-1-r0", "page-1-r1", "page-1-r2", "page-3-r0"]
    );
    let failed = diagnostic(&summary.diagnostics, 2);
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.stage, "layout");
    assert_eq!(failed.error_code.as_deref(), Some("layout_failed"));
    assert!(
        failed
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("layout session failed"),
        "{failed:?}"
    );
    assert!(!root.join("page-0002.checkpoint").exists());
    assert!(root.join("page-0001.checkpoint").is_file());
    assert!(root.join("page-0003.checkpoint").is_file());
    assert_eq!(
        (
            summary.completed_pages,
            summary.failed_pages,
            summary.cancelled
        ),
        (2, 1, false)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_render_failure_is_terminal_for_its_page_only() {
    let root = temp_root("render-fail");
    let mut session = ScriptedSession::new(&default_answers());
    let mut layout = layout();
    let mut renderer = FakeRenderer {
        fail_pages: vec![2],
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1, 2],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    assert_eq!(session.ids(), ["page-1-r0", "page-1-r1", "page-1-r2"]);
    let failed = diagnostic(&summary.diagnostics, 2);
    assert_eq!(failed.stage, "render");
    assert_eq!(failed.error_code.as_deref(), Some("render_failed"));
    assert!(!root.join("page-0002.checkpoint").exists());
    assert_eq!((summary.completed_pages, summary.failed_pages), (1, 1));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn empty_assemblies_commit_degenerated_with_the_raw_outputs() {
    let root = temp_root("empty");
    let mut answers = default_answers();
    for id in ["page-1-r0", "page-1-r1", "page-1-r2"] {
        answers.push((id, "", FinishReason::Eos));
    }
    let mut session = ScriptedSession::new(&answers);
    let mut layout = layout();
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    // The frozen retry fired for every empty region.
    assert_eq!(
        session.ids(),
        [
            "page-1-r0",
            "page-1-r1",
            "page-1-r2",
            "page-1-r0-retry",
            "page-1-r1-retry",
            "page-1-r2-retry"
        ]
    );
    assert_eq!(read_page_markdown(&root, 1), "");
    let committed = checkpoint(&root, 1);
    assert!(committed.degenerated);
    assert!(!committed.truncated);
    assert!(
        committed
            .raw
            .as_deref()
            .is_some_and(|raw| raw == "page-0001.raw"),
        "{:?}",
        committed.raw
    );
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("page-0001.raw")).unwrap())
            .unwrap();
    assert_eq!(raw.as_array().unwrap().len(), 3);
    assert!(
        committed.warnings.contains(&"empty_ocr_output".to_owned()),
        "{:?}",
        committed.warnings
    );
    assert!(committed.warnings.contains(&"degenerated".to_owned()));
    assert!(committed.warnings.contains(&"region_retried:3".to_owned()));
    assert!(committed.warnings.contains(&"region_empty:3".to_owned()));
    assert_eq!((summary.completed_pages, summary.degenerated_pages), (1, 1));
    let entry = diagnostic(&summary.diagnostics, 1);
    assert_eq!(entry.status, "completed");
    assert!(entry.warnings.contains(&"degenerated".to_owned()));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_truncated_region_marks_the_page_truncated() {
    let root = temp_root("truncated");
    let mut answers = default_answers();
    answers[0].2 = FinishReason::MaxTokens;
    let mut session = ScriptedSession::new(&answers);
    let mut layout = layout();
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1],
        &root,
        &compatibility,
        &CancellationToken::new(),
        false,
    )
    .unwrap();
    let committed = checkpoint(&root, 1);
    assert!(committed.truncated);
    assert!(!committed.degenerated);
    assert!(
        committed.warnings.contains(&"truncated".to_owned()),
        "{:?}",
        committed.warnings
    );
    assert_eq!(summary.truncated_pages, 1);
    let document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("page-0001.json")).unwrap())
            .unwrap();
    assert_eq!(document["termination"], "max_tokens");
    let audit: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("page-0001.region-audit.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(audit["regions"][0]["finish"], "max_tokens");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_cancellation_after_the_decodes_commits_nothing_for_that_page() {
    let root = temp_root("cancel");
    let token = CancellationToken::new();
    let mut session = ScriptedSession::new(&default_answers());
    session.cancel_on = Some(("page-2-r0".to_owned(), token.clone()));
    let mut layout = layout();
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let compatibility = compatibility();
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[1, 2, 3],
        &root,
        &compatibility,
        &token,
        false,
    )
    .unwrap();
    assert!(token.is_cancelled());
    // Page 1 committed before the cancellation; pages 2 and 3 did not.
    assert!(root.join("page-0001.checkpoint").is_file());
    assert!(!root.join("page-0002.checkpoint").exists());
    assert!(!root.join("page-0003.checkpoint").exists());
    assert!(!root.join("page-0002.region-audit.json").exists());
    assert_eq!(
        session.ids(),
        ["page-1-r0", "page-1-r1", "page-1-r2", "page-2-r0"]
    );
    assert!(summary.cancelled);
    assert_eq!(
        (
            summary.selected_pages,
            summary.completed_pages,
            summary.failed_pages
        ),
        (3, 1, 0)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn merge_blocks_folds_adjacent_text_regions_into_one_stitched_task() {
    // Page 1: two stacked text regions (left edge within ±5, small gap) and
    // a table between nothing — the two texts merge into ONE task whose
    // request image is the stitched canvas; the table task follows.
    let regions = vec![
        region(0, 22, 2.0, 2.0, 40.0, 20.0),
        region(1, 22, 2.0, 24.0, 50.0, 20.0),
        region(2, 21, 30.0, 46.0, 10.0, 10.0),
    ];
    let mut layout = layout();
    layout.pages.insert(4, regions);
    let mut session = ScriptedSession::new(&[
        ("page-4-r0", "merged body", FinishReason::Eos),
        ("page-4-r1", "<fcel>a<nl>", FinishReason::Eos),
    ]);
    let mut renderer = FakeRenderer {
        fail_pages: Vec::new(),
        renders: RefCell::new(Vec::new()),
    };
    let root = temp_root("merge-e2e");
    let summary = run(
        &mut session,
        &mut layout,
        &mut renderer,
        &[4],
        &root,
        &compatibility(),
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    assert_eq!(summary.completed_pages, 1);
    // ONE task for the two merged texts plus one for the table.
    let requests = session.requests.borrow();
    let merged_ids: Vec<&str> = requests
        .iter()
        .filter(|r| r.images[0].id.starts_with("page-4-"))
        .map(|r| r.images[0].id.as_str())
        .collect();
    assert_eq!(merged_ids, ["page-4-r0", "page-4-r1"]);
    // The merged task's request image is the stitched canvas: the head
    // crop is 41 x 21 px (D-11) and the member 51 x 21, so the canvas is
    // 51 x 42 — the running-max width and the sum of heights.
    let merged = requests
        .iter()
        .find(|r| r.images[0].id == "page-4-r0")
        .expect("merged task");
    assert_eq!((merged.images[0].width, merged.images[0].height), (51, 42));
    let audit: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("page-0004.region-audit.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(audit["regions"].as_array().unwrap().len(), 2);
    assert_eq!(audit["regions"][0]["merged_members"], 2);
    let _ = std::fs::remove_dir_all(&root);
    drop(summary);
}
