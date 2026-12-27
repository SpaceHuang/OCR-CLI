//! Standalone MTMD probe binary.
//!
//! `llama_cpp_2` (with `mtmd`) is a declared dependency on macOS and, since
//! the WP.2 Windows build freeze, on Windows too — matching the
//! `llama_mtmd` runtime gate. The probe builds on both; other targets get a
//! diagnostic so the workspace still compiles everywhere.
//!
//! One job per invocation by default:
//!
//! | variable | meaning | default |
//! |---|---|---|
//! | `OCRX_RUNTIME_MODEL` | model GGUF | required |
//! | `OCRX_RUNTIME_MMPROJ` | multimodal projector GGUF | required |
//! | `OCRX_RUNTIME_IMAGE` | image file | required |
//! | `OCRX_RUNTIME_PROMPT` | prompt; when it contains the MTMD marker the image goes there, otherwise the marker is prepended | the Ovis whole-page prompt |
//! | `OCRX_RUNTIME_MAX_TOKENS` | generation cap | 16384 |
//! | `OCRX_RUNTIME_CANCEL_AFTER` | stop after this many tokens | none |
//! | `OCRX_RUNTIME_USE_GPU` | `0` for CPU | GPU |
//! | `OCRX_RUNTIME_IMAGE_MIN_TOKENS` / `OCRX_RUNTIME_IMAGE_MAX_TOKENS` | image token budget handed to the projector | 1024 / 1024 |
//!
//! With `OCRX_RUNTIME_JOBS=<file>` the model loads once and the probe runs
//! every job in the file sequentially, each on a fresh context — the
//! single-slot equivalent of a sequential server. A job file is a sequence of
//! records: a header line `image<TAB>max_tokens<TAB>prompt_bytes` followed by
//! that many bytes of prompt and a newline. Each job prints a header line
//! `@@@ job <index> termination=<why> bytes=<n> agree=<yes|no|na>` followed by
//! the `n` raw output bytes and a newline.
//!
//! `OCRX_RUNTIME_WINDOW_WIDTH=K` (default 1) runs each job as `K` parallel
//! sequences of one context, all fed the same prompt, and reports sequence 0.
//! That is the shape of the runtime's windowed decode, where several pages
//! share every decode step; the point is to see how a wider step changes the
//! numbers (the `agree` field says whether the `K` copies came out equal).

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod probe {
    use std::num::NonZeroU32;
    use std::path::Path;

    use llama_cpp_2::context::params::LlamaContextParams;
    use llama_cpp_2::llama_backend::LlamaBackend;
    use llama_cpp_2::llama_batch::LlamaBatch;
    use llama_cpp_2::model::{
        LlamaModel,
        params::{LlamaModelParams, LlamaSplitMode},
    };
    use llama_cpp_2::mtmd::{
        MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputText, mtmd_default_marker,
    };
    use llama_cpp_2::token::LlamaToken;

    /// One image to decode. `prompt` may position the MTMD marker itself.
    struct Job {
        image: String,
        prompt: String,
        max_tokens: usize,
        cancel_after: Option<usize>,
    }

    type ProbeError = Box<dyn std::error::Error>;

    /// What one job produced.
    struct Decoded {
        text: String,
        termination: &'static str,
        /// With several parallel sequences: whether they all came out equal.
        agree: Option<bool>,
    }

    /// The decode state of one sequence.
    struct Sequence {
        /// The token to feed at the next step; `None` once the sequence ended.
        next: Option<LlamaToken>,
        position: i32,
        output: Vec<u8>,
        termination: &'static str,
    }

    pub fn run() -> Result<(), ProbeError> {
        let model_path = std::env::var("OCRX_RUNTIME_MODEL")?;
        let mmproj_path = std::env::var("OCRX_RUNTIME_MMPROJ")?;
        let backend = LlamaBackend::init()?;
        let use_gpu = std::env::var("OCRX_RUNTIME_USE_GPU").map_or(true, |v| v != "0");
        let model_layers = if use_gpu { u32::MAX } else { 0 };
        let mut model_params = LlamaModelParams::default()
            .with_n_gpu_layers(model_layers)
            .with_split_mode(LlamaSplitMode::None);
        if !use_gpu {
            // Mirror the runtime's CPU fix (llama_mtmd.rs): llama.cpp rejects
            // the default main_gpu=0 when no backend device exists in a
            // CPU-only build (M-8) — without this the probe's CPU mode fails
            // at model load instead of probing generation.
            model_params = model_params.with_main_gpu(-1);
        }
        let model = LlamaModel::load_from_file(&backend, Path::new(&model_path), &model_params)?;
        let mut mtmd = MtmdContext::init_from_file(
            &mmproj_path,
            &model,
            &MtmdContextParams {
                use_gpu,
                image_min_tokens: std::env::var("OCRX_RUNTIME_IMAGE_MIN_TOKENS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1024),
                image_max_tokens: std::env::var("OCRX_RUNTIME_IMAGE_MAX_TOKENS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1024),
                ..Default::default()
            },
        )?;

        let batch = std::env::var("OCRX_RUNTIME_JOBS").is_ok();
        let jobs = if batch {
            read_jobs(&std::env::var("OCRX_RUNTIME_JOBS")?)?
        } else {
            vec![job_from_env()?]
        };
        let width: usize = std::env::var("OCRX_RUNTIME_WINDOW_WIDTH")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|width| *width > 0)
            .unwrap_or(1);
        for (index, job) in jobs.iter().enumerate() {
            let decoded = generate(&backend, &model, &mut mtmd, use_gpu, job, width)?;
            if batch {
                let agree = match decoded.agree {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "na",
                };
                eprintln!(
                    "runtime_progress job={}/{} termination={}",
                    index + 1,
                    jobs.len(),
                    decoded.termination
                );
                println!(
                    "@@@ job {index} termination={} bytes={} agree={agree}\n{}",
                    decoded.termination,
                    decoded.text.len(),
                    decoded.text
                );
            } else {
                eprintln!("runtime_termination={}", decoded.termination);
                println!("{}", decoded.text);
            }
        }
        Ok(())
    }

    /// The single job the environment variables describe.
    fn job_from_env() -> Result<Job, ProbeError> {
        Ok(Job {
            image: std::env::var("OCRX_RUNTIME_IMAGE")?,
            prompt: std::env::var("OCRX_RUNTIME_PROMPT").unwrap_or_else(|_| {
                "\nExtract all readable content from the image in natural human reading order and output the result as a single Markdown document. For charts or images, represent them using an HTML image tag: <img src=\"images/bbox_{left}_{top}_{right}_{bottom}.jpg\" />, where left, top, right, bottom are bounding box coordinates scaled to [0, 1000). Format formulas as LaTeX. Format tables as HTML: <table>...</table>. Transcribe all other text as standard Markdown.\nPreserve the original text without translation or paraphrasing.".to_owned()
            }),
            max_tokens: std::env::var("OCRX_RUNTIME_MAX_TOKENS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(16_384),
            cancel_after: std::env::var("OCRX_RUNTIME_CANCEL_AFTER")
                .ok()
                .and_then(|v| v.parse().ok()),
        })
    }

    /// Decodes one image greedily on a fresh context and returns the output
    /// with why generation ended. With `width > 1` the same prompt runs as
    /// `width` parallel sequences of that context and every decode step
    /// carries all of them at once, the way the runtime's window decodes
    /// several pages together; the result is sequence 0's.
    fn generate(
        backend: &LlamaBackend,
        model: &LlamaModel,
        mtmd: &mut MtmdContext,
        use_gpu: bool,
        job: &Job,
        width: usize,
    ) -> Result<Decoded, ProbeError> {
        let bitmap = MtmdBitmap::from_file(mtmd, &job.image, false)?;
        let chunks = mtmd.tokenize(
            MtmdInputText {
                // Chat templates place text around the image slot (e.g.
                // "User: <__image__>OCR:\nAssistant:\n"); only prepend the
                // default marker when the caller did not position it.
                text: {
                    let marker: &str = mtmd_default_marker();
                    if job.prompt.contains(marker) {
                        job.prompt.clone()
                    } else {
                        format!("{marker}{}", job.prompt)
                    }
                },
                add_special: true,
                parse_special: true,
            },
            &[&bitmap],
        )?;
        // `n_ctx` is the context's total; each sequence gets its share.
        let ctx_params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(
                16_384_u32.saturating_mul(u32::try_from(width)?),
            ))
            .with_n_seq_max(u32::try_from(width)?)
            .with_op_offload(use_gpu)
            .with_offload_kqv(use_gpu);
        let mut ctx = model.new_context(backend, ctx_params)?;

        // Prompt first: every sequence gets the same chunks and samples its
        // first token from the logits its own evaluation left behind.
        let mut sequences: Vec<Sequence> = Vec::with_capacity(width);
        for seq_id in 0..width {
            let position =
                chunks.eval_chunks(mtmd, &mut ctx, 0, i32::try_from(seq_id)?, 512, true)?;
            let mut sequence = Sequence {
                next: None,
                position,
                output: Vec::new(),
                termination: "max_tokens",
            };
            let token = argmax(ctx.get_logits())?;
            if model.vocab().is_eog(token) {
                sequence.termination = "eos";
            } else {
                sequence
                    .output
                    .extend_from_slice(&model.vocab().token_to_piece(token, false, None));
                sequence.next = Some(token);
            }
            sequences.push(sequence);
        }

        for generated in 1..job.max_tokens {
            if job.cancel_after.is_some_and(|limit| generated >= limit) {
                for sequence in &mut sequences {
                    if sequence.next.is_some() {
                        sequence.termination = "cancelled";
                        sequence.next = None;
                    }
                }
                break;
            }
            let mut batch = LlamaBatch::new(width, i32::try_from(width)?);
            let mut active = Vec::new();
            for (seq_id, sequence) in sequences.iter_mut().enumerate() {
                let Some(token) = sequence.next else {
                    continue;
                };
                batch.add(token, sequence.position, &[i32::try_from(seq_id)?], true)?;
                sequence.position += 1;
                active.push(seq_id);
            }
            if active.is_empty() {
                break;
            }
            ctx.decode(&mut batch)?;
            for (i, seq_id) in active.iter().enumerate() {
                let token = argmax(ctx.get_logits_ith(i32::try_from(i)?))?;
                let sequence = &mut sequences[*seq_id];
                if model.vocab().is_eog(token) {
                    sequence.termination = "eos";
                    sequence.next = None;
                } else {
                    sequence
                        .output
                        .extend_from_slice(&model.vocab().token_to_piece(token, false, None));
                    sequence.next = Some(token);
                }
            }
        }

        let first = &sequences[0];
        Ok(Decoded {
            text: String::from_utf8_lossy(&first.output).into_owned(),
            termination: first.termination,
            agree: (width > 1).then(|| {
                sequences.iter().all(|sequence| {
                    sequence.output == first.output && sequence.termination == first.termination
                })
            }),
        })
    }

    /// The token with the highest logit (`Iterator::max_by` picks the last
    /// of equal maxima).
    fn argmax(logits: &[f32]) -> Result<LlamaToken, ProbeError> {
        let (index, _) = logits
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .ok_or("empty logits")?;
        Ok(LlamaToken::new(i32::try_from(index)?))
    }

    /// Parses a job file: `image<TAB>max_tokens<TAB>prompt_bytes` newline,
    /// the prompt, newline; repeated.
    fn read_jobs(path: &str) -> Result<Vec<Job>, ProbeError> {
        let bytes = std::fs::read(path)?;
        let mut at = 0;
        let mut jobs = Vec::new();
        while at < bytes.len() {
            let newline = at
                + bytes[at..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .ok_or("job file: header without newline")?;
            let header = std::str::from_utf8(&bytes[at..newline])?;
            let mut fields = header.split('\t');
            let image = fields.next().ok_or("job file: image")?.to_owned();
            let max_tokens = fields.next().ok_or("job file: max_tokens")?.parse()?;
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
                image,
                prompt,
                max_tokens,
                cancel_after: None,
            });
        }
        Ok(jobs)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    probe::run()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() {
    eprintln!(
        "mtmd-generate-probe: the llama_cpp_2 runtime is not built on this target; \
         run on macOS or Windows (plan WP.2/W3.1)."
    );
    std::process::exit(1);
}
