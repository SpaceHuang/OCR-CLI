//! The ONNX layout detector: preprocess → run → decode → original-pixel
//! regions. One session, one page per call (`run` needs `&mut self` in the
//! pinned ort line); the scan drives pages serially.

use std::path::Path;
use std::sync::OnceLock;

use image::{ImageBuffer, imageops::FilterType};

use crate::{LABELS, LayoutError, TARGET_SIZE};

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
    /// Class id (index into the frozen 23-label vocabulary).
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

    /// Detects layout regions on one page. `rgb8` is tightly packed
    /// RGB8 of `width × height` (the rendered page bitmap).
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
/// into original-pixel regions above `threshold`, sorted top-left first.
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
        let class_id = row[0];
        if class_id < 0.0 || class_id.fract() != 0.0 {
            continue;
        }
        let Ok(class_id) = usize::try_from(class_id as i64) else {
            continue;
        };
        let Some(&label) = LABELS.get(class_id) else {
            continue;
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TABLE_CLASS_ID;

    #[test]
    fn label_vocabulary_is_frozen_and_table_is_routed() {
        assert_eq!(LABELS.len(), 23);
        assert_eq!(LABELS[TABLE_CLASS_ID], "table");
        assert_eq!(LABELS[22], "text");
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
}
