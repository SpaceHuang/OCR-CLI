//! Backend harness: runs a job file through the production llama.cpp
//! backend path — the runtime factory, `EncodedTask` validation, and the
//! windowed decode the scan submits to — instead of the probe's own
//! generation loop. It exists for the runtime-consistency gate (G1) of the
//! region-native pipeline plan: production image budget, production prompt
//! composition, outputs framed for a paired comparison.
//!
//! Like `mtmd-generate-probe`, it builds on macOS and Windows (the
//! `llama_mtmd` runtime gate); other targets get a diagnostic.
//!
//! | variable | meaning | default |
//! |---|---|---|
//! | `OCRX_RUNTIME_MODEL` / `OCRX_RUNTIME_MMPROJ` | model and projector GGUF | required |
//! | `OCRX_RUNTIME_JOBS` | job file (below) | required |
//! | `OCRX_RUNTIME_IMAGE_BUDGET` | `N` (both projector limits fixed to N) or `MIN:MAX` (range) | `1024` |
//! | `OCRX_RUNTIME_CONTEXT_SIZE` | single-stream context size | 20480 |
//! | `OCRX_RUNTIME_BATCH_DEPTH` | window depth the runtime reserves capacity for | 8 |
//! | `OCRX_RUNTIME_WINDOW_WIDTH` | tasks per `generate_window` call | 1 |
//! | `OCRX_RUNTIME_USE_GPU` | `0` for CPU | GPU |
//!
//! A job file is a sequence of records: a header line
//! `rgb<TAB>width<TAB>height<TAB>max_tokens<TAB>placement<TAB>prompt_bytes`
//! followed by that many bytes of prompt and a newline. `rgb` names a raw
//! RGB8 file of `width * height * 3` bytes — there is no decoder on this
//! path, so the pixels are exactly the ones the caller measured.
//! `placement` is `b` (image before the prompt) or `p` (the prompt carries
//! the image marker). Each job prints `@@@ job <index> finish=<reason>
//! bytes=<n>` followed by the `n` raw output bytes and a newline.

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod harness {
    use std::path::{Path, PathBuf};

    use ocrx_inference_api::{
        BackendId, EncodedTask, GenerationParams, ImageBudget, ImageInput, ImagePlacement,
        RuntimeFactory, RuntimeLoadRequest, WINDOW_DEPTH,
    };
    use ocrx_primitives::CancellationToken;
    use ocrx_runtime::LlamaRuntimeFactory;

    /// One decode: raw pixels, prompt (which may carry the image marker), cap.
    struct Job {
        rgb: PathBuf,
        width: u32,
        height: u32,
        max_tokens: u32,
        placement: ImagePlacement,
        prompt: String,
    }

    type HarnessError = Box<dyn std::error::Error>;

    pub fn run() -> Result<(), HarnessError> {
        let model =
            PathBuf::from(std::env::var_os("OCRX_RUNTIME_MODEL").ok_or("OCRX_RUNTIME_MODEL")?);
        let mmproj =
            PathBuf::from(std::env::var_os("OCRX_RUNTIME_MMPROJ").ok_or("OCRX_RUNTIME_MMPROJ")?);
        let jobs_path = std::env::var("OCRX_RUNTIME_JOBS")?;
        let image_budget = image_budget(
            &std::env::var("OCRX_RUNTIME_IMAGE_BUDGET").unwrap_or_else(|_| "1024".to_owned()),
        )?;
        let context_size = number("OCRX_RUNTIME_CONTEXT_SIZE").unwrap_or(20_480);
        let batch_depth = number("OCRX_RUNTIME_BATCH_DEPTH").unwrap_or(WINDOW_DEPTH as u32);
        let width = std::env::var("OCRX_RUNTIME_WINDOW_WIDTH")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|width| *width > 0)
            .unwrap_or(1);
        let use_gpu = std::env::var("OCRX_RUNTIME_USE_GPU").map_or(true, |value| value != "0");
        // The factory only tells GPU from CPU; the id is echoed, not probed.
        let device = if use_gpu {
            if cfg!(target_os = "macos") {
                "metal"
            } else {
                "cuda"
            }
        } else {
            "cpu"
        };
        let jobs = read_jobs(Path::new(&jobs_path))?;
        eprintln!(
            "runtime_loading jobs={} image_budget={image_budget:?} context_size={context_size} \
             batch_depth={batch_depth} window_width={width} device={device}",
            jobs.len()
        );
        let mut handle = LlamaRuntimeFactory.create(&RuntimeLoadRequest {
            model_path: model,
            mmproj_path: mmproj,
            device: BackendId::new(device)?,
            context_size,
            image_budget,
            batch_depth: batch_depth as usize,
        })?;
        eprintln!(
            "runtime_loaded image_token_limit={}",
            handle.image_token_limit
        );
        for (window_index, window) in jobs.chunks(width).enumerate() {
            let tasks = window
                .iter()
                .map(job_to_task)
                .collect::<Result<Vec<EncodedTask>, HarnessError>>()?;
            let results =
                handle
                    .backend
                    .generate_window(tasks, &CancellationToken::new(), &mut |_, _| {});
            for (slot, result) in results.into_iter().enumerate() {
                let index = window_index * width + slot;
                match result {
                    Ok(output) => println!(
                        "@@@ job {index} finish={} bytes={}\n{}",
                        output.native_finish_reason.as_str(),
                        output.text.len(),
                        output.text
                    ),
                    Err(error) => {
                        let message = error.to_string();
                        println!(
                            "@@@ job {index} finish=error bytes={}\n{message}",
                            message.len()
                        )
                    }
                }
            }
        }
        Ok(())
    }

    /// `N` pins both projector limits; `MIN:MAX` is a range.
    fn image_budget(spec: &str) -> Result<ImageBudget, HarnessError> {
        match spec.split_once(':') {
            None => Ok(ImageBudget::Fixed(spec.parse()?)),
            Some((min_tokens, max_tokens)) => Ok(ImageBudget::range(
                min_tokens.trim().parse()?,
                max_tokens.trim().parse()?,
            )?),
        }
    }

    /// A positive `u32` environment value.
    fn number(name: &str) -> Option<u32> {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value| *value > 0)
    }

    /// The encoded task of one job: greedy, no override, no retry sampling —
    /// what a first-attempt region decode submits.
    fn job_to_task(job: &Job) -> Result<EncodedTask, HarnessError> {
        let rgb8 = std::fs::read(&job.rgb)?;
        let expected = job.width as usize * job.height as usize * 3;
        if rgb8.len() != expected {
            return Err(format!(
                "{}: {} bytes of rgb8 for {}x{} (expected {expected})",
                job.rgb.display(),
                rgb8.len(),
                job.width,
                job.height
            )
            .into());
        }
        Ok(EncodedTask {
            prompt: job.prompt.clone(),
            images: vec![ImageInput::new("img", job.width, job.height, rgb8)?],
            image_placement: job.placement,
            generation: GenerationParams {
                max_output_tokens: job.max_tokens,
                temperature_milli: 0,
                thinking: false,
            },
            image_tokens_override: None,
            retry_sampling: None,
            repetition_guard: ocrx_inference_api::RepetitionGuard::EarlyStop,
        })
    }

    /// Parses a job file: `rgb<TAB>width<TAB>height<TAB>max_tokens<TAB>placement<TAB>prompt_bytes`
    /// newline, the prompt, newline; repeated.
    fn read_jobs(path: &Path) -> Result<Vec<Job>, HarnessError> {
        let bytes = std::fs::read(path)?;
        let mut at = 0;
        let mut jobs = Vec::new();
        while at < bytes.len() {
            let newline = at
                + bytes[at..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .ok_or("job file: header without newline")?;
            let header = std::str::from_utf8(&bytes[at..newline])?;
            let mut fields = header.split('\t');
            let rgb = PathBuf::from(fields.next().ok_or("job file: rgb")?);
            let width = fields.next().ok_or("job file: width")?.parse()?;
            let height = fields.next().ok_or("job file: height")?.parse()?;
            let max_tokens = fields.next().ok_or("job file: max_tokens")?.parse()?;
            let placement = match fields.next().ok_or("job file: placement")? {
                "b" => ImagePlacement::BeforePrompt,
                "p" => ImagePlacement::InPrompt,
                other => return Err(format!("job file: unknown placement {other}").into()),
            };
            let prompt_bytes: usize = fields.next().ok_or("job file: prompt_bytes")?.parse()?;
            at = newline + 1;
            let end = at + prompt_bytes;
            let prompt = String::from_utf8(
                bytes
                    .get(at..end)
                    .ok_or("job file: prompt is truncated")?
                    .to_vec(),
            )?;
            at = end + 1;
            jobs.push(Job {
                rgb,
                width,
                height,
                max_tokens,
                placement,
                prompt,
            });
        }
        Ok(jobs)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    harness::run()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() {
    eprintln!(
        "mtmd-backend-harness: the llama_cpp_2 runtime is not built on this target; \
         run on macOS or Windows."
    );
    std::process::exit(1);
}
