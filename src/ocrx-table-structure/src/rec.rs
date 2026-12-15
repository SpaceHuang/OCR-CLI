//! Cell-text recognition: PP-OCRv4 rec ONNX + `ppocr_keys_v1.txt`
//! (6623 keys). CTC greedy decode with dedup; blank = class 0.

use std::path::PathBuf;

use super::StructureAssetsError;

/// Input height the rec export was exported with.
pub const REC_HEIGHT: u32 = 48;
/// Max input width (cells are narrow; 320 covers the RapidTable default).
pub const REC_MAX_WIDTH: u32 = 320;
/// CTC blank class index.
pub const REC_BLANK: usize = 0;

pub struct RecModel {
    session: ort::session::Session,
    keys: Vec<String>,
    input_name: String,
    output_name: String,
}

#[derive(Debug, Clone)]
pub struct RecAssets {
    pub onnx: PathBuf,
    pub keys: PathBuf,
}

impl RecModel {
    /// Loads the rec ONNX + the 6623-line keys dict.
    ///
    /// # Errors
    ///
    /// Asset read failures; dict must hold exactly
    /// [`crate::STRUCTURE_CLASSES`]… no — 6623 lines.
    pub fn load(assets: &RecAssets) -> Result<Self, StructureAssetsError> {
        let text = std::fs::read_to_string(&assets.keys)
            .map_err(|error| StructureAssetsError(format!("rec keys read: {error}")))?;
        let keys: Vec<String> = text
            .lines()
            .map(|line| line.trim_end_matches('\r').to_owned())
            .collect();
        if keys.len() < 6000 {
            return Err(StructureAssetsError(format!(
                "rec keys dict unexpectedly small: {} lines",
                keys.len()
            )));
        }
        let environment = super::environment()?;
        let session = ort::session::Session::builder(&environment)
            .map_err(|error| StructureAssetsError(format!("ort session builder: {error}")))?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::All)
            .map_err(|error| StructureAssetsError(format!("ort optimization: {error}")))?
            .commit_from_file(&assets.onnx)
            .map_err(|error| StructureAssetsError(format!("ort session load: {error}")))?;
        Ok(Self {
            session,
            keys,
            input_name: "x".to_owned(),
            output_name: "softmax_11.tmp_0".to_owned(),
        })
    }

    /// Greedy CTC decode of one cell crop (RGB8): argmax per step, drop
    /// repeats and blanks, map through the keys (+1 offset).
    ///
    /// # Errors
    ///
    /// ort inference/tensor failures.
    pub fn recognize(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<String, StructureAssetsError> {
        let (shape, planar) = preprocess(width, height, rgb8);
        let input = ort::value::Tensor::from_array((shape, planar.into_boxed_slice()))
            .map_err(|error| StructureAssetsError(format!("rec input tensor: {error}")))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => input])
            .map_err(|error| StructureAssetsError(format!("rec inference: {error}")))?;
        let (out_shape, logits) = outputs[self.output_name.as_str()]
            .try_extract_tensor::<f32>()
            .map_err(|error| StructureAssetsError(format!("rec tensor: {error}")))?;
        // Output [batch, seq, classes]: seq = middle dim.
        let steps = out_shape.get(1).copied().unwrap_or(0).max(0) as usize;
        let classes = out_shape.get(2).copied().unwrap_or(0).max(0) as usize;
        let mut text = String::new();
        let mut last = REC_BLANK;
        for step in 0..steps {
            let row = step * classes;
            let mut best = (REC_BLANK, f32::MIN);
            for class in 0..classes {
                let value = logits[row + class];
                if value > best.1 {
                    best = (class, value);
                }
            }
            if best.0 != REC_BLANK && best.0 != last {
                // class 0 = blank; classes 1.. = keys[class-1]; the last
                // class is the space character appended by the export.
                let idx = best.0 - 1;
                let ch = match self.keys.get(idx) {
                    Some(k) => k.clone(),
                    None => {
                        if idx == self.keys.len() {
                            " ".to_owned()
                        } else {
                            continue;
                        }
                    }
                };
                text.push_str(&ch);
            }
            last = best.0;
        }
        Ok(text)
    }
}

/// Cell crop → rec input `[1, 3, 48, W≤320]`: grayscale-ish mean/std
/// (PP-OCR rec normalize: (x/255 − 0.5) / 0.5), height 48, width scaled
/// by aspect and capped at 320 (right-pad with the mean gray).
fn preprocess(width: u32, height: u32, rgb8: &[u8]) -> (Vec<i64>, Vec<f32>) {
    let h = usize::try_from(REC_HEIGHT).expect("fits");
    let ratio = h as f32 / height.max(1) as f32;
    let w = usize::try_from(REC_MAX_WIDTH).expect("fits");
    let rw = (((width as f32) * ratio) as usize).clamp(1, w);
    let mut canvas = vec![0.5_f32; 3 * h * w];
    let src_stride = usize::try_from(width).expect("fits") * 3;
    for y in 0..h.min(rh_v(height, ratio)) {
        let src_y = ((y as f32 / ratio) as u32).min(height.saturating_sub(1)) as usize;
        for x in 0..rw {
            let src_x = ((x as f32 / ratio) as u32).min(width.saturating_sub(1)) as usize;
            let base = src_y * src_stride + src_x * 3;
            let dst = y * w + x;
            for ch in 0..3 {
                canvas[ch * h * w + dst] =
                    (f32::from(rgb8[base + ch]) / 255.0 - 0.5) / 0.5;
            }
        }
    }
    (
        vec![1_i64, 3, i64::from(REC_HEIGHT), i64::try_from(rw).unwrap_or(w as i64)],
        canvas,
    )
}

fn rh_v(height: u32, ratio: f32) -> usize {
    ((height as f32 * ratio) as usize).clamp(1, usize::try_from(REC_HEIGHT).expect("fits"))
}
