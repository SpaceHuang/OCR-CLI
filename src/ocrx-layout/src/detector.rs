//! The ONNX layout detector: preprocess → run → decode → original-pixel
//! regions. One session, one page per call (`run` needs `&mut self` in the
//! pinned ort line); the scan drives pages serially.
//!
//! Two decoders sit on the same session run:
//!
//! * [`LayoutDetector::detect`] serves the whole-page routing path. It keeps
//!   the rows above a threshold whose class is one of the first
//!   [`ROUTING_LABEL_COUNT`] labels and returns them as clamped, sorted
//!   [`LayoutRegion`]s. Its output is part of the default scan path's
//!   byte-identity contract.
//! * [`LayoutDetector::detect_full`] serves the region-native page pipeline.
//!   It returns every valid row in model order, each with the query index
//!   that addresses the relation and reading-order logits, and leaves
//!   thresholding, duplicate removal and ordering to the caller.

use std::path::Path;
use std::sync::OnceLock;

use image::{ImageBuffer, imageops::FilterType};

use crate::{LABELS, LayoutError, ROUTING_LABEL_COUNT, TARGET_SIZE};

/// The process-wide ONNX Runtime environment (one per process, by ORT
/// contract); created on first detector load and reused afterwards.
static ENVIRONMENT: OnceLock<ort::environment::Environment> = OnceLock::new();

pub fn environment() -> Result<ort::environment::Environment, LayoutError> {
    if let Some(env) = ENVIRONMENT.get() {
        return Ok(env.clone());
    }
    let env = ort::environment::init()
        .build()
        .map_err(|e| LayoutError::ModelLoad(e.to_string()))?;
    let _ = ENVIRONMENT.set(env.clone());
    Ok(env)
}

/// One detected layout region, mapped back to original-page pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutRegion {
    /// Class id (index into [`LABELS`]; always below
    /// [`ROUTING_LABEL_COUNT`] here).
    pub class_id: usize,
    /// Frozen label string.
    pub label: &'static str,
    /// Detector confidence in `[0, 1]`.
    pub score: f32,
    /// Axis-aligned bounding box in original pixels: `[x0, y0, x1, y1]`,
    /// clamped to the page.
    pub bbox: [u32; 4],
    /// The raw quadrilateral in original pixels — kept for skew-aware
    /// routing later.
    pub quad: [[f32; 2]; 4],
}

/// One detector row before any post-processing.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutRow {
    /// Class id (index into [`LABELS`]).
    pub class_id: usize,
    /// Frozen label string.
    pub label: &'static str,
    /// Detector score, whatever its value.
    pub score: f32,
    /// The quadrilateral in original pixels, in the detector's point order:
    /// neither clamped to the page nor reordered.
    pub quad: [[f32; 2]; 4],
    /// The query the row came from. Several rows can share a query; this is
    /// the index that addresses the `rel` and `roor` matrices.
    pub query_index: u32,
}

/// The unfiltered output of one detector run, for callers that do the layout
/// post-processing themselves.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutDetections {
    /// Every valid row, in model order.
    pub rows: Vec<LayoutRow>,
    /// Relation logits between the queries (`fetch_name_3`), `side × side`,
    /// row-major: `rel[a * side + b]` belongs to the ordered pair (query
    /// `a`, query `b`).
    pub rel: Vec<f32>,
    /// Reading-order logits (`fetch_name_4`), laid out like `rel`.
    pub roor: Vec<f32>,
    /// Side of the two square logit matrices.
    pub side: usize,
}

/// The loaded ONNX layout model.
pub struct LayoutDetector {
    _environment: ort::environment::Environment,
    session: ort::session::Session,
}

impl LayoutDetector {
    /// Loads the pinned `layout.onnx`.
    ///
    /// # Errors
    ///
    /// [`LayoutError::ModelLoad`] when the environment cannot be created
    /// (one per process, by ONNX Runtime contract) or the file cannot be
    /// read / the graph fails to initialize.
    pub fn load(model_path: &Path) -> Result<Self, LayoutError> {
        let environment = environment()?;
        let session = ort::session::Session::builder(&environment)
            .map_err(|e| LayoutError::ModelLoad(e.to_string()))?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::All)
            .map_err(|e| LayoutError::ModelLoad(e.to_string()))?
            .commit_from_file(model_path)
            .map_err(|e| LayoutError::ModelLoad(format!("{}: {}", model_path.display(), e)))?;
        Ok(Self {
            _environment: environment,
            session,
        })
    }

    /// Detects layout regions on one page for the whole-page routing path.
    /// `rgb8` is tightly packed RGB8 of `width × height` (the rendered page
    /// bitmap).
    ///
    /// # Errors
    ///
    /// [`LayoutError::InvalidInput`] for a size/pixel mismatch,
    /// [`LayoutError::Inference`] for a session failure, and
    /// [`LayoutError::Output`] for an unexpected output tensor shape.
    pub fn detect(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
        threshold: f32,
    ) -> Result<Vec<LayoutRegion>, LayoutError> {
        let outputs = self.run(width, height, rgb8)?;
        let (shape, data) = outputs["fetch_name_0"]
            .try_extract_tensor::<f32>()
            .map_err(|e| LayoutError::Output(e.to_string()))?;
        if shape.len() != 2 || shape[1] != 10 {
            return Err(LayoutError::Output(format!(
                "fetch_name_0 shape {shape:?} is not [rows, 10]"
            )));
        }
        let rows = usize::try_from(shape[0])
            .map_err(|_| LayoutError::Output("row count overflows usize".into()))?;
        let flat = data.get(..rows * 10).ok_or_else(|| {
            LayoutError::Output(format!(
                "fetch_name_0 holds {} floats, expected {}",
                data.len(),
                rows * 10
            ))
        })?;
        Ok(decode_rows(flat, width, height, threshold))
    }

    /// Runs the detector and returns its raw output for the region-native
    /// page pipeline: every valid row in model order — no threshold, no
    /// duplicate removal, no ordering — with the relation and reading-order
    /// logits the official post-processing derives the reading order from.
    ///
    /// Rows whose class id is outside [`LABELS`] or whose score is not
    /// finite are left out, and so is their query index.
    ///
    /// # Errors
    ///
    /// As [`Self::detect`], plus [`LayoutError::Output`] when the query
    /// indices do not line up with the rows or the logit matrices are not
    /// square.
    pub fn detect_full(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<LayoutDetections, LayoutError> {
        let outputs = self.run(width, height, rgb8)?;

        let (shape, data) = outputs["fetch_name_0"]
            .try_extract_tensor::<f32>()
            .map_err(|e| LayoutError::Output(e.to_string()))?;
        if shape.len() != 2 || shape[1] != 10 {
            return Err(LayoutError::Output(format!(
                "fetch_name_0 shape {shape:?} is not [rows, 10]"
            )));
        }
        let row_count = usize::try_from(shape[0])
            .map_err(|_| LayoutError::Output("row count overflows usize".into()))?;
        let flat = data.get(..row_count * 10).ok_or_else(|| {
            LayoutError::Output(format!(
                "fetch_name_0 holds {} floats, expected {}",
                data.len(),
                row_count * 10
            ))
        })?;

        let (shape, data) = outputs["fetch_name_2"]
            .try_extract_tensor::<i64>()
            .map_err(|e| LayoutError::Output(e.to_string()))?;
        let query_count = unbatched_len(&shape[..], "fetch_name_2")?;
        let queries = data.get(..query_count).ok_or_else(|| {
            LayoutError::Output(format!(
                "fetch_name_2 holds {} indices, expected {query_count}",
                data.len()
            ))
        })?;
        if query_count != row_count {
            return Err(LayoutError::Output(format!(
                "fetch_name_2 holds {query_count} query indices for {row_count} rows"
            )));
        }

        let (rel, side) = square_matrix(&outputs["fetch_name_3"], "fetch_name_3")?;
        let (roor, roor_side) = square_matrix(&outputs["fetch_name_4"], "fetch_name_4")?;
        if roor_side != side {
            return Err(LayoutError::Output(format!(
                "fetch_name_4 side {roor_side} differs from fetch_name_3 side {side}"
            )));
        }

        Ok(LayoutDetections {
            rows: decode_full_rows(flat, queries, width, height),
            rel,
            roor,
            side,
        })
    }

    /// Validates the page bitmap, preprocesses it and runs the session.
    fn run(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<ort::session::SessionOutputs<'_>, LayoutError> {
        if width == 0 || height == 0 {
            return Err(LayoutError::InvalidInput(format!(
                "page size {width}x{height} is empty"
            )));
        }
        let expected = usize::try_from(width)
            .and_then(|w| usize::try_from(height).map(|h| w.checked_mul(h)))
            .map_err(|_| LayoutError::InvalidInput("page size overflows usize".into()))?
            .and_then(|px| px.checked_mul(3))
            .ok_or_else(|| LayoutError::InvalidInput("page size overflows usize".into()))?;
        if rgb8.len() != expected {
            return Err(LayoutError::InvalidInput(format!(
                "pixel buffer is {} bytes, expected {expected} for {width}x{height} RGB8",
                rgb8.len()
            )));
        }

        let chw = preprocess(width, height, rgb8)?;
        let outputs = self
            .session
            .run(ort::inputs![
                "im_shape" => ort::value::Tensor::from_array((vec![1i64, 2], vec![TARGET_SIZE as f32, TARGET_SIZE as f32])).map_err(|e| LayoutError::Inference(e.to_string()))?,
                "image" => ort::value::Tensor::from_array((vec![1i64, 3, i64::from(TARGET_SIZE), i64::from(TARGET_SIZE)], chw)).map_err(|e| LayoutError::Inference(e.to_string()))?,
                "scale_factor" => ort::value::Tensor::from_array((vec![1i64, 2], vec![1.0_f32, 1.0_f32])).map_err(|e| LayoutError::Inference(e.to_string()))?,
            ])
            .map_err(|e| LayoutError::Inference(e.to_string()))?;
        Ok(outputs)
    }
}

/// Length of a tensor that the graph emits either as `[n]` or as `[1, n]`.
fn unbatched_len(shape: &[i64], name: &str) -> Result<usize, LayoutError> {
    let len = match shape {
        [len] | [1, len] => *len,
        _ => {
            return Err(LayoutError::Output(format!(
                "{name} shape {shape:?} is neither [n] nor [1, n]"
            )));
        }
    };
    usize::try_from(len)
        .map_err(|_| LayoutError::Output(format!("{name} length {len} is negative")))
}

/// Copies a square float tensor emitted as `[s, s]` or `[1, s, s]` into a
/// row-major matrix, returning it with its side.
fn square_matrix(output: &ort::value::Value, name: &str) -> Result<(Vec<f32>, usize), LayoutError> {
    let (shape, data) = output
        .try_extract_tensor::<f32>()
        .map_err(|e| LayoutError::Output(format!("{name}: {e}")))?;
    let side = match &shape[..] {
        [side, second] | [1, side, second] if side == second => usize::try_from(*side)
            .map_err(|_| LayoutError::Output(format!("{name} side {side} is negative")))?,
        _ => {
            return Err(LayoutError::Output(format!(
                "{name} shape {shape:?} is neither [s, s] nor [1, s, s]"
            )));
        }
    };
    let cells = side.checked_mul(side).ok_or_else(|| {
        LayoutError::Output(format!("{name} side {side} overflows usize when squared"))
    })?;
    let matrix = data.get(..cells).ok_or_else(|| {
        LayoutError::Output(format!(
            "{name} holds {} floats, expected {cells}",
            data.len()
        ))
    })?;
    Ok((matrix.to_vec(), side))
}

/// Preprocess: RGB8 → 800×800 cubic stretch → /255 → CHW f32.
fn preprocess(width: u32, height: u32, rgb8: &[u8]) -> Result<Vec<f32>, LayoutError> {
    let buffer: ImageBuffer<image::Rgb<u8>, &[u8]> = ImageBuffer::from_raw(width, height, rgb8)
        .ok_or_else(|| LayoutError::InvalidInput("pixel buffer does not match dims".into()))?;
    let resized =
        image::imageops::resize(&buffer, TARGET_SIZE, TARGET_SIZE, FilterType::CatmullRom);
    let mut chw = vec![0.0_f32; 3 * TARGET_SIZE as usize * TARGET_SIZE as usize];
    let plane = TARGET_SIZE as usize * TARGET_SIZE as usize;
    for (i, px) in resized.pixels().enumerate() {
        chw[i] = f32::from(px[0]) / 255.0;
        chw[plane + i] = f32::from(px[1]) / 255.0;
        chw[2 * plane + i] = f32::from(px[2]) / 255.0;
    }
    Ok(chw)
}

/// Decodes `[cls_id, score, x0,y0, x1,y1, x2,y2, x3,y3]` rows in 800-space
/// into original-pixel regions for the whole-page routing path: rows with a
/// routing class above `threshold`, clamped to the page, sorted top-left
/// first.
fn decode_rows(data: &[f32], width: u32, height: u32, threshold: f32) -> Vec<LayoutRegion> {
    let w = width as f32;
    let h = height as f32;
    let target = TARGET_SIZE as f32;
    let mut regions = Vec::new();
    for row in data.chunks_exact(10) {
        let score = row[1];
        if !score.is_finite() || score < threshold {
            continue;
        }
        // `vertical_text` and `vision_footnote` exist in the model but were
        // never routed on this path.
        let Some(class_id) = valid_class_id(row[0]).filter(|id| *id < ROUTING_LABEL_COUNT) else {
            continue;
        };
        let label = LABELS[class_id];
        let sx = w / target;
        let sy = h / target;
        let mut quad = [[0.0_f32; 2]; 4];
        for (c, point) in quad.iter_mut().enumerate() {
            point[0] = (row[2 + c * 2] * sx).clamp(0.0, w);
            point[1] = (row[3 + c * 2] * sy).clamp(0.0, h);
        }
        let xs = quad.map(|p| p[0]);
        let ys = quad.map(|p| p[1]);
        let x0 = xs[0].min(xs[1]).min(xs[2]).min(xs[3]);
        let y0 = ys[0].min(ys[1]).min(ys[2]).min(ys[3]);
        let x1 = xs[0].max(xs[1]).max(xs[2]).max(xs[3]);
        let y1 = ys[0].max(ys[1]).max(ys[2]).max(ys[3]);
        regions.push(LayoutRegion {
            class_id,
            label,
            score,
            bbox: [
                x0.floor().max(0.0) as u32,
                y0.floor().max(0.0) as u32,
                x1.ceil().min(w) as u32,
                y1.ceil().min(h) as u32,
            ],
            quad,
        });
    }
    regions.sort_by_key(|r| (r.bbox[1], r.bbox[0]));
    regions
}

/// Decodes every valid row for [`LayoutDetector::detect_full`]: model order,
/// quads scaled to original pixels but not clamped, each row paired with the
/// query index at the same position.
fn decode_full_rows(data: &[f32], queries: &[i64], width: u32, height: u32) -> Vec<LayoutRow> {
    let sx = width as f32 / TARGET_SIZE as f32;
    let sy = height as f32 / TARGET_SIZE as f32;
    data.chunks_exact(10)
        .zip(queries)
        .filter_map(|(row, &query)| {
            let class_id = valid_class_id(row[0])?;
            let Ok(query_index) = u32::try_from(query) else {
                return None;
            };
            if !row[1].is_finite() {
                return None;
            }
            let mut quad = [[0.0_f32; 2]; 4];
            for (c, point) in quad.iter_mut().enumerate() {
                point[0] = row[2 + c * 2] * sx;
                point[1] = row[3 + c * 2] * sy;
            }
            Some(LayoutRow {
                class_id,
                label: LABELS[class_id],
                score: row[1],
                quad,
                query_index,
            })
        })
        .collect()
}

/// The class id carried by a row when it is a whole number inside [`LABELS`].
fn valid_class_id(value: f32) -> Option<usize> {
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 {
        return None;
    }
    let class_id = usize::try_from(value as i64).ok()?;
    (class_id < LABELS.len()).then_some(class_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ROUTING_LABEL_COUNT, TABLE_CLASS_ID};

    #[test]
    fn label_vocabulary_is_the_models_and_table_is_routed() {
        assert_eq!(LABELS.len(), 25);
        assert_eq!(LABELS[TABLE_CLASS_ID], "table");
        assert_eq!(LABELS[22], "text");
        assert_eq!(LABELS[23], "vertical_text");
        assert_eq!(LABELS[24], "vision_footnote");
        assert_eq!(ROUTING_LABEL_COUNT, 23);
    }

    #[test]
    fn detect_drops_the_two_labels_the_routing_path_never_knew() {
        let mut data = vec![0.0_f32; 40];
        for (row, class) in [(0, 22.0), (1, 23.0), (2, 24.0), (3, 21.0)] {
            data[row * 10] = class;
            data[row * 10 + 1] = 0.9;
        }
        let regions = decode_rows(&data, 800, 800, 0.5);
        assert_eq!(
            regions.iter().map(|r| r.class_id).collect::<Vec<_>>(),
            [22, TABLE_CLASS_ID]
        );
    }

    /// A detector row: class, score and an axis-aligned 10×5 box in 800-space.
    fn full_row(class: f32, score: f32, x: f32, y: f32) -> [f32; 10] {
        [
            class,
            score,
            x,
            y,
            x + 10.0,
            y,
            x + 10.0,
            y + 5.0,
            x,
            y + 5.0,
        ]
    }

    /// Whether two quads agree point by point within `1e-6` pixels.
    fn quads_close(actual: [[f32; 2]; 4], expected: [[f32; 2]; 4]) -> bool {
        actual
            .iter()
            .flatten()
            .zip(expected.iter().flatten())
            .all(|(a, b)| (f64::from(*a) - f64::from(*b)).abs() < 1e-6)
    }

    /// Whether two scores are the same `f32` value.
    fn same_score(a: f32, b: f32) -> bool {
        (f64::from(a) - f64::from(b)).abs() < 1e-7
    }

    #[test]
    fn full_decode_keeps_model_order_and_pairs_query_indices() {
        let rows = [
            full_row(23.0, 0.9, 100.0, 100.0),
            full_row(21.0, 0.95, 400.0, 50.0),
            full_row(99.5, 0.9, 0.0, 0.0),
            full_row(22.0, f32::NAN, 0.0, 0.0),
            full_row(24.0, 0.2, 0.0, 0.0),
        ];
        let mut data = Vec::new();
        for row in &rows {
            data.extend_from_slice(row);
        }
        let queries = [7_i64, 7, 9, 10, 300];
        let decoded = decode_full_rows(&data, &queries, 1600, 800);
        assert_eq!(
            decoded
                .iter()
                .map(|r| (r.class_id, r.query_index))
                .collect::<Vec<_>>(),
            [(23, 7), (21, 7), (24, 300)]
        );
        assert_eq!(decoded[0].label, "vertical_text");
        // x scales 2×, y 1×; the detector's point order is kept.
        let expected = [
            [200.0, 100.0],
            [220.0, 100.0],
            [220.0, 105.0],
            [200.0, 105.0],
        ];
        assert!(
            quads_close(decoded[0].quad, expected),
            "{:?}",
            decoded[0].quad
        );
        assert!(same_score(decoded[1].score, 0.95));
        assert!(same_score(decoded[2].score, 0.2));
    }

    #[test]
    fn full_decode_leaves_quads_unclamped_and_negative_queries_out() {
        let data = full_row(22.0, 0.9, -50.0, 790.0);
        assert!(decode_full_rows(&data, &[-1_i64], 800, 800).is_empty());
        let decoded = decode_full_rows(&data, &[4_i64], 800, 800);
        let expected = [
            [-50.0, 790.0],
            [-40.0, 790.0],
            [-40.0, 795.0],
            [-50.0, 795.0],
        ];
        assert!(
            quads_close(decoded[0].quad, expected),
            "{:?}",
            decoded[0].quad
        );
    }

    #[test]
    fn tensor_shapes_are_accepted_with_or_without_a_batch_dimension() {
        assert_eq!(unbatched_len(&[300], "x").unwrap(), 300);
        assert_eq!(unbatched_len(&[1, 300], "x").unwrap(), 300);
        assert!(
            unbatched_len(&[-1], "x")
                .unwrap_err()
                .to_string()
                .contains("x length -1 is negative")
        );
        assert!(unbatched_len(&[2, 3], "x").is_err());

        // The session hands out dynamic values; a typed tensor converts into
        // one with `into_dyn`.
        let matrix = |shape: Vec<i64>, data: Vec<f32>| {
            ort::value::Tensor::from_array((shape, data))
                .unwrap()
                .into_dyn()
        };
        let batched = matrix(vec![1, 2, 2], vec![1.0, 2.0, 3.0, 4.0]);
        assert_eq!(
            square_matrix(&batched, "m").unwrap(),
            (vec![1.0, 2.0, 3.0, 4.0], 2)
        );
        let plain = matrix(vec![2, 2], vec![5.0; 4]);
        assert_eq!(square_matrix(&plain, "m").unwrap().1, 2);
        let lopsided = matrix(vec![2, 3], vec![0.0; 6]);
        assert_eq!(
            square_matrix(&lopsided, "m").unwrap_err().to_string(),
            "layout output decode failed: m shape [2, 3] is neither [s, s] nor [1, s, s]"
        );
    }

    #[test]
    fn decode_maps_800_space_quads_to_original_pixels() {
        // Two rows in 800-space on a 1600×1600 page (scale 2.0×2.0):
        // a confident table quad and a low-score text row (filtered).
        let mut data = vec![0.0_f32; 30];
        data[0] = TABLE_CLASS_ID as f32;
        data[1] = 0.9;
        // quad (100,100)-(300,100)-(300,200)-(100,200) in 800-space
        data[2..10].copy_from_slice(&[100.0, 100.0, 300.0, 100.0, 300.0, 200.0, 100.0, 200.0]);
        data[10] = 22.0;
        data[11] = 0.2; // below threshold
        let regions = decode_rows(&data, 1600, 1600, 0.5);
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        assert_eq!(r.label, "table");
        assert!((r.score - 0.9).abs() < f32::EPSILON);
        // scale 2.0: (200,200)-(600,400), clamped+rounded into the page
        assert_eq!(r.bbox, [200, 200, 600, 400]);
        assert!((r.quad[0][0] - 200.0).abs() < f32::EPSILON);
    }

    #[test]
    fn decode_clamps_out_of_range_quads_and_sorts_top_left() {
        let mut data = vec![0.0_f32; 30];
        // A quad partially outside the 800-space, placed lower on the page.
        data[0] = 22.0;
        data[1] = 0.8;
        data[2..10].copy_from_slice(&[100.0, 700.0, 900.0, 700.0, 900.0, 900.0, 100.0, 900.0]);
        // A confident region higher on the page, declared later in the list.
        data[10] = 22.0;
        data[11] = 0.8;
        data[12..20].copy_from_slice(&[100.0, 50.0, 300.0, 50.0, 300.0, 90.0, 100.0, 90.0]);
        let regions = decode_rows(&data, 1600, 1600, 0.5);
        assert_eq!(regions.len(), 2);
        // Sorted top-left first despite declaration order.
        assert!(regions[0].bbox[1] < regions[1].bbox[1]);
        // The lower region clamps to the 1600-px page (900×2 = 1800 → 1600).
        assert_eq!(regions[1].bbox[3], 1600);
        assert_eq!(regions[1].bbox[2], 1600);
    }

    #[test]
    fn decode_skips_malformed_rows_without_panicking() {
        let mut data = vec![0.0_f32; 30];
        data[0] = -1.0; // negative class id
        data[1] = 0.9;
        data[10] = 99.5; // out-of-vocabulary class id
        data[11] = 0.9;
        data[20] = 21.5; // fractional class id
        data[21] = 0.9;
        assert!(decode_rows(&data, 1600, 1600, 0.5).is_empty());
    }

    /// Integration gate against the pinned PP-DocLayoutV4 official ONNX and
    /// a GT-annotated OmniDocBench table page: the detector must find the
    /// table with IoU ≥ 0.9. Requires `OCRX_LAYOUT_MODEL` (the pinned
    /// `layout.onnx`) and `OCRX_LAYOUT_TEST_IMAGE`.
    #[test]
    #[ignore = "env-gated: OCRX_LAYOUT_MODEL + OCRX_LAYOUT_TEST_IMAGE with the pinned onnx"]
    fn real_model_finds_the_gt_table_on_a_subset_page() {
        let model = std::path::PathBuf::from(
            std::env::var("OCRX_LAYOUT_MODEL").expect("OCRX_LAYOUT_MODEL not set"),
        );
        let image_path = std::path::PathBuf::from(
            std::env::var("OCRX_LAYOUT_TEST_IMAGE").expect("OCRX_LAYOUT_TEST_IMAGE not set"),
        );
        let img = image::open(&image_path)
            .expect("test image decodes")
            .to_rgb8();
        let (width, height) = (img.width(), img.height());
        let mut detector = LayoutDetector::load(&model).expect("model loads");
        let regions = detector
            .detect(width, height, img.as_raw(), 0.5)
            .expect("inference succeeds");
        let tables: Vec<_> = regions
            .iter()
            .filter(|r| r.class_id == TABLE_CLASS_ID)
            .collect();
        assert!(
            !tables.is_empty(),
            "no table region detected on the GT table page"
        );
        // GT table #2 on this page (800-space bbox (132,612,724,671) on a
        // 1104×1576 page) — compare the best-IoU detection.
        let gt = {
            let sx = width as f64 / 800.0;
            let sy = height as f64 / 800.0;
            [132.0 * sx, 612.0 * sy, 724.0 * sx, 671.0 * sy]
        };
        let best = tables
            .iter()
            .map(|r| {
                let (a, b) = (
                    gt,
                    [
                        f64::from(r.bbox[0]),
                        f64::from(r.bbox[1]),
                        f64::from(r.bbox[2]),
                        f64::from(r.bbox[3]),
                    ],
                );
                let x1 = a[0].max(b[0]);
                let y1 = a[1].max(b[1]);
                let x2 = a[2].min(b[2]);
                let y2 = a[3].min(b[3]);
                let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
                let union = (a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - inter;
                inter / union
            })
            .fold(0.0_f64, f64::max);
        assert!(
            best >= 0.9,
            "best table IoU {best:.3} below 0.9 (detections: {:?})",
            tables.iter().map(|r| r.bbox).collect::<Vec<_>>()
        );
    }

    /// Same gate as the test above, but any PNG page serves (the crate decodes
    /// PNG only): `detect_full` must
    /// carry the routing path's rows unchanged, plus the reading-order
    /// inputs.
    #[test]
    #[ignore = "env-gated: OCRX_LAYOUT_MODEL + OCRX_LAYOUT_TEST_IMAGE with the pinned onnx"]
    fn real_model_detect_full_agrees_with_detect_and_carries_logits() {
        let model = std::path::PathBuf::from(
            std::env::var("OCRX_LAYOUT_MODEL").expect("OCRX_LAYOUT_MODEL not set"),
        );
        let image_path = std::path::PathBuf::from(
            std::env::var("OCRX_LAYOUT_TEST_IMAGE").expect("OCRX_LAYOUT_TEST_IMAGE not set"),
        );
        let img = image::open(&image_path)
            .expect("test image decodes")
            .to_rgb8();
        let (width, height) = (img.width(), img.height());
        let mut detector = LayoutDetector::load(&model).expect("model loads");
        let regions = detector
            .detect(width, height, img.as_raw(), 0.5)
            .expect("detect succeeds");
        let full = detector
            .detect_full(width, height, img.as_raw())
            .expect("detect_full succeeds");

        assert!(full.side >= 1);
        assert_eq!(full.rel.len(), full.side * full.side);
        assert_eq!(full.roor.len(), full.side * full.side);
        assert!(
            full.rows
                .iter()
                .all(|row| usize::try_from(row.query_index).expect("u32 fits usize") < full.side)
        );
        assert!(
            !full.rows.is_empty(),
            "the detector emits rows for any page"
        );

        // Every routing row at or above 0.5 comes out of both decoders with
        // the same class, score and quad (before `detect` clamps it).
        let routing: Vec<_> = full
            .rows
            .iter()
            .filter(|row| row.class_id < ROUTING_LABEL_COUNT && row.score >= 0.5)
            .collect();
        assert_eq!(routing.len(), regions.len());
        for region in &regions {
            let row = routing
                .iter()
                .find(|row| row.class_id == region.class_id && same_score(row.score, region.score))
                .expect("detect_full holds the row detect returned");
            for (clamped, raw) in region.quad.iter().zip(row.quad) {
                let (cx, cy) = (
                    raw[0].clamp(0.0, width as f32),
                    raw[1].clamp(0.0, height as f32),
                );
                assert!(
                    (cx - clamped[0]).abs() < 1e-3 && (cy - clamped[1]).abs() < 1e-3,
                    "{clamped:?} vs {raw:?}"
                );
            }
        }
    }
}
