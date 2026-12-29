//! Runtime consistency gate (G1) of the region-native pipeline plan, as an
//! env-gated test.
//!
//! The production llama.cpp backend path — runtime factory, `EncodedTask`
//! validation, the windowed decode submitted one task at a time — loaded
//! with the image budget the paddleocr-vl adapter declares and fed the
//! adapter's chat-template prompt must keep reproducing the upstream
//! reference outputs byte for byte on the recorded crops. The reference is
//! a controlled single-slot llama-server run on the same pixels
//! (`spike/vl18-load/pvl-region-sim/reports/r0-g1-notes.txt`).
//!
//! Env-gated: skipped unless all three are set, because model assets and
//! benchmark-derived crops are not part of the repository.
//! - `OCRX_RUNTIME_MODEL`, `OCRX_RUNTIME_MMPROJ`: the paddleocr-vl GGUFs
//! - `OCRX_G1_CASES`: JSON file of cases `{"image", "tag", "expected"}`;
//!   `image` is resolved relative to that file
//! - `OCRX_G1_DEVICE` (optional): backend id — `metal` on macOS, else `cuda`

use std::path::{Path, PathBuf};

use ocrx_inference_api::{
    BackendId, GenerationParams, ImageInput, ImagePlacement, ProtocolAdapter, RuntimeFactory,
    RuntimeLoadRequest, TaskRequest, WINDOW_DEPTH_HIGH_VRAM,
};
use ocrx_paddleocrvl::adapter::PaddleVLProtocolAdapter;
use ocrx_primitives::CancellationToken;
use ocrx_runtime::LlamaRuntimeFactory;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Case {
    image: PathBuf,
    tag: String,
    expected: String,
}

#[derive(Debug, Deserialize)]
struct Cases {
    cases: Vec<Case>,
}

fn device() -> Result<BackendId, String> {
    let id = std::env::var("OCRX_G1_DEVICE").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "metal".to_owned()
        } else {
            "cuda".to_owned()
        }
    });
    BackendId::new(id).map_err(|error| error.to_string())
}

/// Decodes every case the way a first-attempt region decode is submitted —
/// adapter-encoded template prompt, window of one, no override, no retry
/// sampling — and returns the cases whose output differs from the reference.
fn differing_outputs(
    cases_path: &Path,
    model: &Path,
    mmproj: &Path,
) -> Result<Vec<String>, String> {
    let cases: Cases =
        serde_json::from_str(&std::fs::read_to_string(cases_path).map_err(|e| e.to_string())?)
            .map_err(|error| error.to_string())?;
    let mut handle = LlamaRuntimeFactory
        .create(&RuntimeLoadRequest {
            model_path: model.to_path_buf(),
            mmproj_path: mmproj.to_path_buf(),
            device: device()?,
            context_size: 20_480,
            image_budget: ocrx_paddleocrvl::IMAGE_BUDGET,
            batch_depth: WINDOW_DEPTH_HIGH_VRAM,
        })
        .map_err(|error| error.to_string())?;
    let adapter = PaddleVLProtocolAdapter::new();
    let root = cases_path.parent().unwrap_or(Path::new("."));
    let mut differing = Vec::new();
    for (index, case) in cases.cases.iter().enumerate() {
        let rgb = image::open(root.join(&case.image))
            .map_err(|error| error.to_string())?
            .into_rgb8();
        let (width, height) = (rgb.width(), rgb.height());
        let request = TaskRequest::new(
            ocrx_paddleocrvl::chat_template_prompt(&case.tag),
            vec![
                ImageInput::new("img", width, height, rgb.into_raw())
                    .map_err(|error| error.to_string())?,
            ],
            GenerationParams {
                max_output_tokens: 4096,
                temperature_milli: 0,
                thinking: false,
            },
        )
        .map_err(|error| error.to_string())?;
        let encoded = adapter.encode(request).map_err(|error| error.to_string())?;
        assert_eq!(
            encoded.image_placement,
            ImagePlacement::InPrompt,
            "a template prompt is an in-prompt task"
        );
        let output = handle
            .backend
            .generate_window(vec![encoded], &CancellationToken::new(), &mut |_, _| {})
            .into_iter()
            .next()
            .ok_or("the backend returned no result")?
            .map_err(|error| error.to_string())?;
        if output.text != case.expected {
            differing.push(format!(
                "case {index} ({}): output differs from the reference",
                case.image.display()
            ));
        }
    }
    Ok(differing)
}

#[test]
#[ignore = "env-gated: OCRX_RUNTIME_MODEL / OCRX_RUNTIME_MMPROJ / OCRX_G1_CASES"]
fn backend_path_reproduces_the_upstream_reference_on_the_recorded_crops() {
    let (Some(model), Some(mmproj), Some(cases)) = (
        std::env::var_os("OCRX_RUNTIME_MODEL"),
        std::env::var_os("OCRX_RUNTIME_MMPROJ"),
        std::env::var_os("OCRX_G1_CASES"),
    ) else {
        eprintln!("skipped: set OCRX_RUNTIME_MODEL, OCRX_RUNTIME_MMPROJ and OCRX_G1_CASES");
        return;
    };
    let differing = differing_outputs(Path::new(&cases), Path::new(&model), Path::new(&mmproj))
        .unwrap_or_else(|error| panic!("the G1 run failed: {error}"));
    assert!(
        differing.is_empty(),
        "{} of the recorded crops no longer reproduce the reference:\n{}",
        differing.len(),
        differing.join("\n")
    );
}
