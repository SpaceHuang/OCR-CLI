//! Cell-text recognition: PP-OCRv4 rec ONNX + `ppocr_keys_v1.txt`
//! (6623 keys). CTC greedy decode with dedup; blank = class 0.

use std::path::PathBuf;

use super::StructureAssetsError;

/// Input height the rec export was exported with.
pub const REC_HEIGHT: usize = 48;
/// Max input width (cells are narrow; 320 covers the RapidTable default).
pub const REC_MAX_WIDTH: usize = 320;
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
    /// Asset read failures; dict must hold >= 6000 lines.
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
        let session = super::environment()?;
        let session = ort::session::Session::builder(&session)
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
        let (shape, planar, _rw) = preprocess(width, height, rgb8);
        let input = ort::value::Tensor::from_array((shape, planar.into_boxed_slice()))
            .map_err(|error| StructureAssetsError(format!("rec input tensor: {error}")))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => input])
            .map_err(|error| StructureAssetsError(format!("rec inference: {error}")))?;
        let (out_shape, logits) = outputs[self.output_name.as_str()]
            .try_extract_tensor::<f32>()
            .map_err(|error| StructureAssetsError(format!("rec tensor: {error}")))?;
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

/// Cell crop → rec input `[1, 3, 48, rw]` with `rw = aspect-scaled width
/// clamped to 320`. The tensor shape, data length and row stride all use
/// the SAME `rw` — a mismatch here is an invalid tensor (BLOCK-4).
/// Widths below the max are NOT padded to 320: the export has a dynamic
/// width axis and narrow cells decode fine.
fn preprocess(width: u32, height: u32, rgb8: &[u8]) -> (Vec<i64>, Vec<f32>, usize) {
    let ratio = REC_HEIGHT as f32 / height.max(1) as f32;
    let rw = (((width as f32) * ratio) as usize).clamp(1, REC_MAX_WIDTH);
    let mut canvas = vec![0.5_f32; 3 * REC_HEIGHT * rw];
    let src_stride = usize::try_from(width).expect("fits") * 3;
    let src_h = height as usize;
    for y in 0..REC_HEIGHT {
        let src_y = ((y as f32 / ratio) as usize).min(src_h.saturating_sub(1));
        for x in 0..rw {
            let src_x = ((x as f32 / ratio) as usize).min(width as usize - 1);
            let base = src_y * src_stride + src_x * 3;
            let dst = y * rw + x;
            for ch in 0..3 {
                canvas[ch * REC_HEIGHT * rw + dst] =
                    (f32::from(rgb8[base + ch]) / 255.0 - 0.5) / 0.5;
            }
        }
    }
    (
        vec![
            1_i64,
            3,
            i64::try_from(REC_HEIGHT).expect("fits"),
            i64::try_from(rw).expect("fits"),
        ],
        canvas,
        rw,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BLOCK-4 regression: a narrow cell (rw < 320) must produce a tensor
    /// whose shape and data length agree — the old code allocated a
    /// 320-stride canvas while claiming a `rw`-wide shape.
    #[test]
    fn narrow_cell_preprocess_shape_matches_data() {
        // 40x20 cell → ratio 48/20 = 2.4 → rw = 96 (< 320).
        let (w, h) = (40_u32, 20_u32);
        let rgb8 = vec![128_u8; (w * h * 3) as usize];
        let (shape, data, _rw) = preprocess(w, h, &rgb8);
        assert_eq!(shape, vec![1, 3, 48, 96]);
        assert_eq!(data.len(), 3 * 48 * 96);
        // Normalized gray ≈ (128/255 − 0.5)/0.5 ≈ 0.0039.
        assert!((data[0] - 0.0039).abs() < 0.01);
    }

    #[test]
    fn wide_cell_clamps_to_max_width() {
        let (w, h) = (960_u32, 48_u32);
        let rgb8 = vec![200_u8; (w * h * 3) as usize];
        let (shape, data, _rw) = preprocess(w, h, &rgb8);
        assert_eq!(shape, vec![1, 3, 48, 320]);
        assert_eq!(data.len(), 3 * 48 * 320);
    }
}
