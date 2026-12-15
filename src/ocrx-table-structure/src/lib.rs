//! Rust-native SLANet-plus table structure recognition (ort), the
//! tag-less adapters' table channel for the region rescue.
//!
//! Flow (RapidTable-equivalent, zero Python), semantics verified against
//! the reference implementation and a real scihub table crop
//! (probe: spike/table-structure-rust/assets/probe_structure.py):
//! 1. preprocess: aspect-preserving resize to fit 488×488, zero pad
//!    (bottom-right), `(x/255 − ImageNet mean) / std`, CHW;
//! 2. ort inference → structure logits `[1, seq, 50]` + per-step cell
//!    quads `[1, seq, 8]` as [0,1] fractions of the canvas;
//! 3. greedy argmax decode over the EMBEDDED 48-line dict (ONNX custom
//!    metadata `character`): class 0 = `beg`, class 49 = `eos`, classes
//!    1..48 = dict lines (`<td`, `>`, `<td></td>`, `rowspan="N"` …);
//! 4. cell boxes: `<td`/`<td></td>` steps' quads × (crop_w, crop_h).
//!
//! Assets (Apache-2.0): SLANet-plus ONNX byte-identical to
//! RapidAI/RapidTable v2.0.0; embedded character dict; cell text =
//! PP-OCRv4 rec ONNX + `ppocr_keys_v1.txt`.

use std::path::PathBuf;

pub const STRUCTURE_WIDTH: u32 = 488;
pub const STRUCTURE_HEIGHT: u32 = 488;
/// Class 0 (`beg`) and class 49 (`eos`) bookend the 48 dict lines.
pub const BEG_CLASS: usize = 0;
pub const EOS_CLASS: usize = 49;
pub const STRUCTURE_CLASSES: usize = 50;

/// The exact class layout of the pinned export (embedded `character`
/// metadata, RapidTable v2.0.0 byte-identical weights).
pub const EMBEDDED_DICT: [&str; 48] = [
    "<thead>",
    "</thead>",
    "<tbody>",
    "</tbody>",
    "<tr>",
    "</tr>",
    "<td",
    ">",
    "<td></td>",
    "colspan=\"1\"",
    "colspan=\"2\"",
    "colspan=\"3\"",
    "colspan=\"4\"",
    "colspan=\"5\"",
    "colspan=\"6\"",
    "colspan=\"7\"",
    "colspan=\"8\"",
    "colspan=\"9\"",
    "rowspan=\"1\"",
    "rowspan=\"2\"",
    "rowspan=\"3\"",
    "rowspan=\"4\"",
    "rowspan=\"5\"",
    "rowspan=\"6\"",
    "rowspan=\"7\"",
    "rowspan=\"8\"",
    "rowspan=\"9\"",
    "rowspan=\"10\"",
    "rowspan=\"11\"",
    "rowspan=\"12\"",
    "rowspan=\"13\"",
    "rowspan=\"14\"",
    "rowspan=\"15\"",
    "rowspan=\"16\"",
    "rowspan=\"17\"",
    "rowspan=\"18\"",
    "rowspan=\"19\"",
    "rowspan=\"20\"",
    "<b>",
    "</b>",
    "<s>",
    "</s>",
    "<u>",
    "</u>",
    "<strong>",
    "</strong>",
    "<em>",
    "</em>",
];

#[derive(Debug)]
pub struct StructureAssetsError(String);

impl std::fmt::Display for StructureAssetsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StructureAssetsError {}

fn assets_error(context: &str, error: impl std::fmt::Display) -> StructureAssetsError {
    StructureAssetsError(format!("{context}: {error}"))
}

pub struct StructureModel {
    session: ort::session::Session,
    input_name: String,
}

/// One decoded cell: the tag fragment indices (open = `<td` + attributes +
/// `>`, or the single `<td></td>` token) and the 4-point quad in ORIGINAL
/// crop pixels (fraction × crop dims).
#[derive(Debug, Clone)]
pub struct StructureCell {
    pub open_fragments: Vec<usize>,
    pub close_fragments: Vec<usize>,
    pub quad_crop: [f32; 8],
}

#[derive(Debug)]
pub struct StructureDecode {
    /// Decoded fragment tokens in reading order (the HTML skeleton).
    pub tokens: Vec<String>,
    /// Cells in token order.
    pub cells: Vec<StructureCell>,
}

impl StructureModel {
    /// Loads the ONNX session (the dict is embedded in the export's
    /// metadata — [`EMBEDDED_DICT`] mirrors it; verify with
    /// `onnxruntime` metadata before trusting a re-pinned export).
    ///
    /// # Errors
    ///
    /// ort environment/session failures.
    pub fn load(onnx: &PathBuf) -> Result<Self, StructureAssetsError> {
        let environment = ort::environment::init()
            .build()
            .map_err(|error| assets_error("ort environment", error))?;
        let session = ort::session::Session::builder(&environment)
            .map_err(|error| assets_error("ort session builder", error.to_string()))?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::All)
            .map_err(|error| assets_error("ort optimization", error.to_string()))?
            .commit_from_file(onnx)
            .map_err(|error| assets_error("ort session load", error))?;
        Ok(Self {
            session,
            input_name: "x".to_owned(),
        })
    }

    /// Runs structure recognition on one table crop (RGB8) and returns the
    /// decoded token sequence with cell quads in crop pixels.
    ///
    /// # Errors
    ///
    /// ort inference/tensor failures.
    pub fn recognize(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<StructureDecode, StructureAssetsError> {
        let (shape, canvas) = preprocess(width, height, rgb8);
        let input = ort::value::Tensor::from_array((shape, canvas.into_boxed_slice()))
            .map_err(|error| assets_error("input tensor", error))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => input])
            .map_err(|error| assets_error("ort inference", error))?;
        // Output order (pinned export): scale_0 = bbox quads, scale_1 =
        // structure logits.
        let (bbox_shape, bboxes) = outputs["save_infer_model/scale_0.tmp_0"]
            .try_extract_tensor::<f32>()
            .map_err(|error| assets_error("bbox tensor", error))?;
        let (logits_shape, logits) = outputs["save_infer_model/scale_1.tmp_0"]
            .try_extract_tensor::<f32>()
            .map_err(|error| assets_error("structure tensor", error))?;
        let seq_len = logits_shape
            .iter()
            .find(|d| **d > 1)
            .copied()
            .unwrap_or(0) as usize;
        let row_stride = logits_shape.last().copied().unwrap_or(STRUCTURE_CLASSES as i64) as usize;
        let bbox_stride = bbox_shape.last().copied().unwrap_or(8) as usize;

        let mut tokens = Vec::new();
        let mut cells = Vec::new();
        for step in 0..seq_len {
            let row = step * row_stride;
            let mut best = (BEG_CLASS, f32::MIN);
            for class in 0..STRUCTURE_CLASSES {
                let value = logits[row + class];
                if value > best.1 {
                    best = (class, value);
                }
            }
            if best.0 == EOS_CLASS {
                break;
            }
            if best.0 == BEG_CLASS {
                continue;
            }
            let token: String = EMBEDDED_DICT
                .get(best.0 - 1)
                .copied()
                .map(String::from)
                .unwrap_or_else(|| format!("<unk{}>", best.0));
            let bbox_row = step * bbox_stride;
            let mut quad_crop = [0.0_f32; 8];
            for (slot, point) in quad_crop.iter_mut().enumerate() {
                let fraction = bboxes[bbox_row + slot];
                *point = if slot % 2 == 0 {
                    fraction * width as f32
                } else {
                    fraction * height as f32
                };
            }
            let is_cell = token == "<td" || token == "<td></td>";
            if is_cell {
                cells.push(StructureCell {
                    open_fragments: vec![tokens.len()],
                    close_fragments: Vec::new(),
                    quad_crop,
                    });
            } else if token == ">" {
                if let Some(cell) = cells.last_mut() {
                    cell.close_fragments.push(tokens.len());
                }
            }
            tokens.push(token);
        }
        Ok(StructureDecode { tokens, cells })
    }
}

/// RGB8 → 488×488 canvas: aspect-preserving resize (488/max(w,h)), zero
/// pad (bottom-right), `(x/255 − ImageNet mean) / std`, CHW.
fn preprocess(width: u32, height: u32, rgb8: &[u8]) -> (Vec<i64>, Vec<f32>) {
    let sw = usize::try_from(STRUCTURE_WIDTH).expect("fits");
    let sh = usize::try_from(STRUCTURE_HEIGHT).expect("fits");
    let mut canvas = vec![0.0_f32; 3 * sw * sh];
    let stride = usize::try_from(width).expect("fits") * 3;
    let ratio = STRUCTURE_WIDTH as f32 / width.max(height) as f32;
    let rw = ((width as f32 * ratio) as usize).min(sw);
    let rh = ((height as f32 * ratio) as usize).min(sh);
    let mean = [0.485_f32, 0.456, 0.406];
    let std = [0.229_f32, 0.224, 0.225];
    for y in 0..rh {
        let src_y = ((y as f32 / ratio) as u32).min(height - 1) as usize;
        for x in 0..rw {
            let src_x = ((x as f32 / ratio) as u32).min(width - 1) as usize;
            let base = src_y * stride + src_x * 3;
            let dst = y * sw + x;
            for ch in 0..3 {
                canvas[ch * sw * sh + dst] =
                    (f32::from(rgb8[base + ch]) / 255.0 - mean[ch]) / std[ch];
            }
        }
    }
    (
        vec![1_i64, 3, i64::from(STRUCTURE_HEIGHT), i64::from(STRUCTURE_WIDTH)],
        canvas,
    )
}
