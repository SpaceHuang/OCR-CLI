//! In-Rust layout detection (route "B"): the pinned PP-DocLayoutV4 official
//! ONNX export executed through ONNX Runtime — zero Python on the scan hot
//! path.
//!
//! Scope: load the pinned `layout.onnx`, preprocess a rendered page
//! (800×800 cubic stretch, /255, CHW — the official `inference.yml` spec),
//! decode the `[cls_id, score, quad×4]` output rows back into original-
//! pixel regions, and expose them to the scan pipeline's region router.
//! `LayoutDetector::detect` does that for the whole-page routing path;
//! `LayoutDetector::detect_full` additionally returns the unfiltered rows
//! with the relation and reading-order logits, which the region-native page
//! pipeline's post-processing ([`postprocess`]) consumes. Business concerns
//! (which regions route to which VLM task, markdown assembly) belong to
//! `ocrx-scan`.
//!
//! Coordinate contract (spike-verified 2026-12-09 against OmniDocBench GT,
//! IoU ≈ 1.0 on table regions): the graph is queried with
//! `scale_factor = [1, 1]`, so `fetch_name_0` rows are plain 800-space
//! coordinates; this crate maps them back to original pixels itself. The
//! graph-internal rescale semantics stay out of the picture entirely.

pub mod detector;
pub mod postprocess;

pub use postprocess::{
    Candidate, PostProcessConfig, PostProcessError, Quad, Region, compute_reading_order,
    compute_reading_order_f64, crop_rect, post_process,
};

/// The 25-label vocabulary of PP-DocLayoutV4 (the model's `inference.yml`
/// `label_list`, order = class id order). The first [`ROUTING_LABEL_COUNT`]
/// entries are the whole-page routing path's vocabulary; `vertical_text` and
/// `vision_footnote` were added with the region-native page pipeline.
pub const LABELS: [&str; 25] = [
    "abstract",
    "algorithm",
    "aside_text",
    "chart",
    "content",
    "display_formula",
    "doc_title",
    "figure_title",
    "footer",
    "footer_image",
    "footnote",
    "formula_number",
    "header",
    "header_image",
    "image",
    "inline_formula",
    "number",
    "paragraph_title",
    "reference",
    "reference_content",
    "seal",
    "table",
    "text",
    "vertical_text",
    "vision_footnote",
];

/// The number of labels [`detector::LayoutDetector::detect`] keeps. The
/// whole-page routing path has never routed `vertical_text` or
/// `vision_footnote`, and dropping them keeps its output unchanged.
pub const ROUTING_LABEL_COUNT: usize = 23;

/// The class id of `table` in [`LABELS`] (the routing target).
pub const TABLE_CLASS_ID: usize = 21;

/// The class id of `display_formula` in [`LABELS`] (formula-task routing).
pub const DISPLAY_FORMULA_CLASS_ID: usize = 5;

/// The class id of `doc_title` in [`LABELS`] (level-1 heading markdown).
pub const DOC_TITLE_CLASS_ID: usize = 6;

/// The class id of `paragraph_title` in [`LABELS`] (level-2 heading
/// markdown).
pub const PARAGRAPH_TITLE_CLASS_ID: usize = 17;

/// The fixed network input side (official `inference.yml` `target_size`).
pub const TARGET_SIZE: u32 = 800;

/// Detector error type (kept local; the scan boundary maps it into the
/// pipeline's error channel).
#[derive(Debug)]
pub enum LayoutError {
    ModelLoad(String),
    Inference(String),
    InvalidInput(String),
    Output(String),
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ModelLoad(m) => write!(f, "layout model load failed: {m}"),
            Self::Inference(m) => write!(f, "layout inference failed: {m}"),
            Self::InvalidInput(m) => write!(f, "layout input rejected: {m}"),
            Self::Output(m) => write!(f, "layout output decode failed: {m}"),
        }
    }
}

impl std::error::Error for LayoutError {}
