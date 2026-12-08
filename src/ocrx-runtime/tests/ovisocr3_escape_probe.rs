//! o3-degeneration-escape spike harness (S2; plan
//! `docs/develop/o3-degeneration-escape-spike-plan-2026-12-03.md` v3,
//! manifest `docs/develop/spike-assets/o3-escape-spike-manifest.json`).
//!
//! Drives one frozen config — or replays the current o3 ladder as the G4
//! baseline — over the frozen 6-page set IN-PROCESS (no pdfium-owner
//! handoff), recording the spike `escape-scan` schema with per-attempt
//! wall-clock (the review BLK-3 gap: product boundary samples carry no
//! timing/termination/audit fields).
//!
//! Env-gated (`OCRX_E2E_MODEL=1`, installed ovisocr3 assets). Knobs:
//! - `OCRX_ESCAPE_MANIFEST` manifest path
//! - `OCRX_ESCAPE_CONFIG` `ARM:param_id` (default `C1:p1150w64`), or
//!   `baseline` for the G4 baseline ladder replay
//! - `OCRX_ESCAPE_OUT_DIR` output dir (default
//!   `docs/develop/spike-assets/escape-run-<run_id>`)
//! - `OCRX_ESCAPE_PAGES` comma list of `page_id` prefixes (default: all)
//! - `OCRX_ESCAPE_REPLICATE` `1`|`2` (G0 double-run marker, default `1`)
//! - `OCRX_ESCAPE_GPU` set to load the runtime with `use_gpu = true`

use ocrx_pdf::{PdfiumRenderer, RenderOptions, fit_pixel_budget};
use ocrx_runtime::{InferenceRequest, LlamaMtmdRuntime, RetrySampling, Runtime};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Instant;

/// Byte-frozen base prompt (identical to `llama_mtmd.rs::LEGACY_PROMPT`;
/// manifest `prompt_construction_rule`: final = base + 0x0A + suffix).
const BASE_PROMPT: &str = "\nExtract all readable content from the image in natural human reading order and output the result as a single Markdown document. For charts or images, represent them using an HTML image tag: <img src=\"images/bbox_{left}_{top}_{right}_{bottom}.jpg\" />, where left, top, right, bottom are bounding box coordinates scaled to [0, 1000). Format formulas as LaTeX. Format tables as HTML: <table>...</table>. Transcribe all other text as standard Markdown.\nPreserve the original text without translation or paraphrasing.";

const MODEL_REV: &str = "7be644a312005c3a55e2c826aee985a5c93d06b2";
const MAX_OUTPUT_TOKENS: u32 = 16_384;
const CONTEXT_SIZE: u32 = 20_480;
const BASE_GRID: u32 = 2048;
const PIXEL_BUDGET: u64 = 2880 * 2880;
/// The current o3 ladder's single sampling point (state.rs rung1).
const LADDER_SAMPLING: (u32, u32) = (1_200, 64);

/// One resolved frozen config (manifest §`frozen_configs`).
#[derive(Debug, Clone)]
enum SpikeConfig {
    Sampling(u32, u32),
    Ratio(u32, u32),
    Dpi(u16),
    Suffix(String),
    /// C6 pre-declared combos (manifest carrier strings).
    ComboSamplingRatio(u32, u32, u32, u32),
    ComboSamplingDpi(u32, u32, u16),
}

/// Spike record (manifest §`record_schema_escape_scan_jsonl`; join key =
/// run_id + replicate + arm + param + page_id + attempt).
// The bool fields are the frozen per-point audit facts the adjudication
// recomputes from (escape/degenerated/nonempty/has_table/thinking), not a
// state machine — the schema is pinned by the manifest, so the lint is
// exempted narrowly here instead of reshaping a frozen wire format.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Serialize)]
struct EscapeRecord {
    schema_version: u32,
    run_id: String,
    replicate: u32,
    candidate_arm: String,
    param_id: String,
    page_id: String,
    official_image_key_stem: String,
    attempt: u32,
    input_sha256: String,
    rgb8_len: usize,
    rgb8_sha256: String,
    render_audit: String,
    dpi: u16,
    perturbed_ratio: Option<String>,
    image_tokens_override: Option<u32>,
    retry_sampling: Option<(u32, u32)>,
    thinking_effective: bool,
    base_prompt_sha256: String,
    final_prompt_sha256: String,
    prompt_sha256: String,
    termination: String,
    degenerated: bool,
    raw_ref: String,
    wall_time_ms: u128,
    escape: bool,
    nonempty: bool,
    has_table: bool,
    per_key_teds: serde_json::Value,
    status: &'static str,
}

fn repo_root() -> PathBuf {
    std::fs::canonicalize(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn pdfium_dir(root: &std::path::Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("OCRX_PDFIUM_LIB_DIR") {
        return PathBuf::from(dir);
    }
    let vendored = root.join("vendor/pdfium/bin");
    if vendored.join("pdfium.dll").is_file() {
        return vendored;
    }
    root.parent()
        .and_then(|d| d.parent())
        .map(|p| p.join("vendor/pdfium/bin"))
        .filter(|p| p.join("pdfium.dll").is_file())
        .expect("pdfium library dir")
}

/// Manifest `prompt_construction_rule`: final = base bytes + 0x0A + suffix.
fn final_prompt(suffix: Option<&str>) -> String {
    match suffix {
        Some(s) => format!("{BASE_PROMPT}\n{s}"),
        None => BASE_PROMPT.to_owned(),
    }
}

/// Escape/degeneration classification (plan §4 G1: 非退化、含表输出 — the
/// eos requirement is what separates a real escape from a repetition-loop
/// fragment that merely contains `<table`).
fn classify(nonempty: bool, finish_reason: &str, has_table: bool) -> (bool, bool) {
    let degenerated = !nonempty || finish_reason == "repetition_loop";
    let escape = nonempty && finish_reason == "eos" && has_table;
    (escape, degenerated)
}

/// Faithful port of `ocrx_scan::ladder::detect_column_bands` (integer
/// semantics; the runtime test crate must not depend on the scan crate,
/// mirroring the raw probe's precedent).
fn detect_column_bands(width: u32, height: u32, rgb8: &[u8]) -> Option<Vec<(u32, u32)>> {
    if width == 0 || height == 0 || rgb8.len() != width as usize * height as usize * 3 {
        return None;
    }
    let target_w = 900_u32;
    let stride_x = (width / target_w).max(1) as usize;
    let stride_y = ((height / width * target_w).max(1) / 2).max(1) as usize;
    let columns = (width as usize / stride_x).max(1);
    let row_lo = (height as usize * 5 / 100 / stride_y) * stride_y;
    let row_hi = (height as usize * 95 / 100 / stride_y) * stride_y;
    let mut ink = vec![0.0_f32; columns];
    for (cx, ink_slot) in ink.iter_mut().enumerate() {
        let x = cx * stride_x;
        let mut dark = 0_usize;
        let mut sampled = 0_usize;
        let mut y = row_lo;
        while y < row_hi {
            let base = (y * width as usize + x) * 3;
            let luminance = u32::from(rgb8[base]) * 299
                + u32::from(rgb8[base + 1]) * 587
                + u32::from(rgb8[base + 2]) * 114;
            if luminance < 48_000 {
                dark += 1;
            }
            sampled += 1;
            y += stride_y;
        }
        *ink_slot = dark as f32 / sampled.max(1) as f32;
    }
    let smoothed: Vec<f32> = (0..columns)
        .map(|i| {
            let lo = i.saturating_sub(3);
            let hi = (i + 4).min(columns);
            ink[lo..hi].iter().sum::<f32>() / (hi - lo) as f32
        })
        .collect();
    let band_lo = columns * 8 / 100;
    let band_hi = columns * 92 / 100;
    if columns < 2 || band_hi <= band_lo {
        return None;
    }
    let median = {
        let mut band = smoothed[band_lo..band_hi].to_vec();
        band.sort_by(f32::total_cmp);
        band[band.len() / 2]
    };
    let threshold = (median * 0.45).max(0.015);
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (i, value) in smoothed[band_lo..band_hi].iter().enumerate() {
        let i = band_lo + i;
        if *value <= threshold {
            if run_start.is_none() {
                run_start = Some(i);
            }
        } else if let Some(start) = run_start.take() {
            runs.push((start, i));
        }
    }
    if let Some(start) = run_start.take() {
        runs.push((start, band_hi));
    }
    if runs.len() < 3 {
        return None;
    }
    let min_col = columns * 12 / 100;
    let mut cuts: Vec<usize> = Vec::new();
    for &(start, end) in &runs[1..runs.len() - 1] {
        let center = usize::midpoint(start, end);
        let mut bounds = vec![band_lo];
        bounds.extend_from_slice(&cuts);
        bounds.push(band_hi);
        let fits = bounds
            .windows(2)
            .all(|pair| center >= pair[0] + min_col && pair[1] >= center + min_col);
        if fits {
            cuts.push(center);
        }
    }
    if cuts.len() + 1 < 2 {
        return None;
    }
    let mut bands = Vec::new();
    let stride_u = stride_x as u32;
    let mut left = band_lo as u32 * stride_u;
    for cut in &cuts {
        let right = *cut as u32 * stride_u;
        bands.push((left, right));
        left = right;
    }
    bands.push((left, width));
    Some(bands)
}

/// C3a carrier: the product's perturbed semantics (pdfium_owner.rs:270-303)
/// — Triangle resize by the ratio, then the frozen pixel-budget fit.
fn apply_ratio(rgb8: Vec<u8>, width: u32, height: u32, num: u32, den: u32) -> (Vec<u8>, u32, u32) {
    if num == den {
        return (rgb8, width, height);
    }
    let scaled_width = ((u64::from(width) * u64::from(num)) / u64::from(den)).max(1) as u32;
    let scaled_height = ((u64::from(height) * u64::from(num)) / u64::from(den)).max(1) as u32;
    let img = image::RgbImage::from_raw(width, height, rgb8).expect("rgb buffer");
    let scaled = image::imageops::resize(
        &img,
        scaled_width,
        scaled_height,
        image::imageops::FilterType::Triangle,
    );
    let (mw, mh, budget_scaled) = fit_pixel_budget(scaled.width(), scaled.height(), PIXEL_BUDGET);
    let final_img = if budget_scaled {
        image::imageops::resize(&scaled, mw, mh, image::imageops::FilterType::Triangle)
    } else {
        scaled
    };
    let (w, h) = (final_img.width(), final_img.height());
    (final_img.into_raw(), w, h)
}

/// The render DPI a config runs at (combo arms carry their own DPI —
/// BLK-3: a combo MUST apply every perturbation it declares).
fn render_dpi_for(config: Option<&SpikeConfig>) -> u16 {
    match config {
        Some(SpikeConfig::Dpi(d) | SpikeConfig::ComboSamplingDpi(_, _, d)) => *d,
        _ => 300,
    }
}

/// The bitmap ratio a config applies after render (combo arms included).
fn ratio_for(config: Option<&SpikeConfig>) -> Option<(u32, u32)> {
    match config {
        Some(SpikeConfig::Ratio(num, den) | SpikeConfig::ComboSamplingRatio(_, _, num, den)) => {
            Some((*num, *den))
        }
        _ => None,
    }
}

/// The repeat-penalty chain a config applies at request build time.
fn sampling_for(config: Option<&SpikeConfig>) -> Option<(u32, u32)> {
    match config {
        Some(
            SpikeConfig::Sampling(p, w)
            | SpikeConfig::ComboSamplingRatio(p, w, ..)
            | SpikeConfig::ComboSamplingDpi(p, w, ..),
        ) => Some((*p, *w)),
        _ => None,
    }
}

fn resolve_config(manifest: &serde_json::Value, arm: &str, param: &str) -> SpikeConfig {
    let entries = manifest["frozen_configs"]
        .as_array()
        .expect("frozen_configs array");
    match (arm, param) {
        ("C6", "combo_c1c3a") => return SpikeConfig::ComboSamplingRatio(1_300, 64, 1, 2),
        ("C6", "combo_c1c3b") => return SpikeConfig::ComboSamplingDpi(1_150, 64, 200),
        _ => {}
    }
    let entry = entries
        .iter()
        .find(|e| e["arm"] == arm && e["param_id"] == param)
        .unwrap_or_else(|| panic!("config {arm}:{param} not frozen in manifest"));
    match arm {
        "C1" => SpikeConfig::Sampling(
            entry["repeat_penalty_milli"].as_u64().expect("penalty") as u32,
            entry["penalty_window"].as_u64().expect("window") as u32,
        ),
        "C3a" => {
            let ratio = entry["perturbed"].as_array().expect("ratio pair");
            SpikeConfig::Ratio(
                ratio[0].as_u64().expect("numerator") as u32,
                ratio[1].as_u64().expect("denominator") as u32,
            )
        }
        "C3b" => SpikeConfig::Dpi(entry["dpi"].as_u64().expect("dpi") as u16),
        "C4" => SpikeConfig::Suffix(entry["suffix"].as_str().expect("suffix").to_owned()),
        other => panic!("unroutable arm {other}"),
    }
}

fn load_runtime(gpu: bool) -> LlamaMtmdRuntime {
    let cache = ocrx_models::default_cache_root();
    let dir = cache.join("ocrx/models/ovisocr3").join(MODEL_REV);
    LlamaMtmdRuntime::load(
        dir.join("quality/model.gguf"),
        dir.join("mmproj.gguf"),
        gpu,
        BASE_GRID,
        CONTEXT_SIZE,
        8,
    )
    .expect("runtime load")
}

struct PageInput {
    page_id: String,
    key_stem: String,
    pdf: PathBuf,
    official_keys: Vec<String>,
}

fn select_pages(
    manifest: &serde_json::Value,
    filter: Option<&str>,
    pdfs_root: &std::path::Path,
) -> Vec<PageInput> {
    let keys = manifest["frozen_table_keys"].as_array().expect("keys");
    let mut pages = Vec::new();
    for p in manifest["frozen_pages"].as_array().expect("pages") {
        let page_id = p["page_id"].as_str().expect("page_id").to_owned();
        if let Some(filter) = filter {
            if !page_id.starts_with(filter) {
                continue;
            }
        }
        let official_keys: Vec<String> = keys
            .iter()
            .filter(|k| k["page_id"] == page_id.as_str())
            .map(|k| k["official_key"].as_str().expect("key").to_owned())
            .collect();
        pages.push(PageInput {
            page_id,
            key_stem: p["official_image_key_stem"]
                .as_str()
                .expect("stem")
                .to_owned(),
            pdf: pdfs_root.join(p["source_pdf"].as_str().expect("pdf")),
            official_keys,
        });
    }
    assert!(!pages.is_empty(), "page filter matched nothing");
    pages
}

#[test]
#[ignore = "env-gated: OCRX_E2E_MODEL=1 with installed ovisocr3 assets"]
fn escape_probe_run() {
    if std::env::var_os("OCRX_E2E_MODEL").is_none() {
        eprintln!("skipped");
        return;
    }
    let root = repo_root();
    let manifest_path = std::env::var_os("OCRX_ESCAPE_MANIFEST")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("docs/develop/spike-assets/o3-escape-spike-manifest.json"));
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).expect("manifest"))
            .expect("manifest json");
    let mode = std::env::var("OCRX_ESCAPE_CONFIG").unwrap_or_else(|_| "C1:p1150w64".to_owned());
    // Multi-config single-load sweep (S2-1 matrix): a comma-separated
    // ARM:param list runs every config under one model load.
    let is_baseline = mode == "baseline";
    let resolved: Vec<(String, String, Option<SpikeConfig>)> = if is_baseline {
        vec![("BASELINE".to_owned(), "ladder".to_owned(), None)]
    } else {
        mode.split(',')
            .map(|s| s.trim().to_owned())
            .map(|m| {
                let (a, p) = m.split_once(':').expect("CONFIG as ARM:param_id");
                (
                    a.to_owned(),
                    p.to_owned(),
                    Some(resolve_config(&manifest, a, p)),
                )
            })
            .collect()
    };
    let replicate: u32 = std::env::var("OCRX_ESCAPE_REPLICATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let page_filter = std::env::var("OCRX_ESCAPE_PAGES").ok();
    let gpu = std::env::var_os("OCRX_ESCAPE_GPU").is_some();
    // Benchmark assets (the 1,651 single-page PDFs) are not in git; point
    // this at a checkout that has them (e.g. the main working tree).
    let pdfs_root = std::env::var_os("OCRX_ESCAPE_PDFS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("benchmarks/omnidocbench"));

    let run_id = format!(
        "{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        std::process::id()
    );
    let out_dir = std::env::var_os("OCRX_ESCAPE_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            root.join("docs/develop/spike-assets")
                .join(format!("escape-run-{run_id}"))
        });
    std::fs::create_dir_all(out_dir.join("raw")).expect("out dir");
    let sink = out_dir.join(format!("escape-scan-{run_id}.jsonl"));

    let mut runtime = load_runtime(gpu);
    let renderer =
        PdfiumRenderer::new(std::fs::canonicalize(pdfium_dir(&root)).expect("pdfium dir"));
    let pages = select_pages(&manifest, page_filter.as_deref(), &pdfs_root);
    let base_prompt_sha = ocrx_core::sha256(BASE_PROMPT.as_bytes());

    for (arm, param, config) in &resolved {
        let config = config.clone();
        let render_dpi = render_dpi_for(config.as_ref());

        let attempts: Vec<(u32, Option<SpikeConfig>)> = if is_baseline {
            vec![
                (1, None),
                (
                    2,
                    Some(SpikeConfig::Sampling(LADDER_SAMPLING.0, LADDER_SAMPLING.1)),
                ),
                (3, None),
                (4, None),
            ]
        } else {
            vec![(1, config.clone())]
        };

        for page in &pages {
            let input_sha256 = ocrx_core::sha256_file(&page.pdf).expect("pdf readable");

            for (attempt_no, attempt_config) in attempts.iter().map(|(n, c)| (*n, c.clone())) {
                let (mut width, mut height, rgb8_rendered) = {
                    let (image, _meta_a, _meta_b) = renderer
                        .render_page_rgb8_with_audit(
                            &page.pdf,
                            0,
                            RenderOptions {
                                dpi: render_dpi,
                                ..Default::default()
                            },
                        )
                        .expect("render");
                    let (w, h) = (image.width(), image.height());
                    (w, h, image.into_raw())
                };
                let mut rgb8 = rgb8_rendered;
                let mut perturbed_ratio = None;

                let band_split = is_baseline && attempt_no == 4;
                if let (Some((num, den)), false) = (ratio_for(config.as_ref()), band_split) {
                    let (r, w, h) = apply_ratio(std::mem::take(&mut rgb8), width, height, num, den);
                    rgb8 = r;
                    width = w;
                    height = h;
                    perturbed_ratio = Some(format!("{num}/{den}"));
                }
                let grid_override = if is_baseline && (attempt_no == 3 || attempt_no == 4) {
                    Some(BASE_GRID)
                } else {
                    None
                };
                let attempt_sampling = sampling_for(attempt_config.as_ref());
                let sampling = match (attempt_sampling, is_baseline, attempt_no) {
                    (Some((p, w)), _, _) => Some((p, w)),
                    (None, true, 2) => Some(LADDER_SAMPLING),
                    _ => None,
                };
                let suffix = match &attempt_config {
                    Some(SpikeConfig::Suffix(s)) => Some(s.as_str()),
                    _ => None,
                };
                let final_prompt = final_prompt(suffix);

                let started = Instant::now();
                let (termination, nonempty, has_table, raw_text, band_count) = if band_split {
                    // rung3 replay: detect bands (fallback = single full-width
                    // band), decode each band greedy on the retry grid, merge.
                    let bands = detect_column_bands(width, height, &rgb8)
                        .unwrap_or_else(|| vec![(0, width)]);
                    let mut merged = String::new();
                    let mut any_loop = false;
                    let mut all_eos = true;
                    for (x0, x1) in &bands {
                        let bw = (*x1 - *x0) as usize;
                        let mut band_rgb = Vec::with_capacity(bw * height as usize * 3);
                        for row in 0..height as usize {
                            let start = row * width as usize * 3 + *x0 as usize * 3;
                            band_rgb.extend_from_slice(&rgb8[start..start + bw * 3]);
                        }
                        let mut request = InferenceRequest::new(
                            1,
                            *x1 - *x0,
                            height,
                            band_rgb,
                            MAX_OUTPUT_TOKENS,
                        )
                        .expect("band request");
                        if let Some(tokens) = grid_override {
                            request = request.with_image_tokens_override(tokens);
                        }
                        let response = runtime
                            .generate_with_progress(
                                request,
                                &ocrx_core::CancellationToken::new(),
                                &mut |_| {},
                            )
                            .expect("band generate");
                        merged.push_str(&response.raw_output);
                        if response.finish_reason == "repetition_loop" {
                            any_loop = true;
                        }
                        if response.finish_reason != "eos" {
                            all_eos = false;
                        }
                    }
                    let termination = if any_loop {
                        "repetition_loop".to_owned()
                    } else if all_eos {
                        "eos".to_owned()
                    } else {
                        "max_tokens".to_owned()
                    };
                    let nonempty = !merged.trim().is_empty();
                    let has_table = merged.contains("<table");
                    (termination, nonempty, has_table, merged, Some(bands.len()))
                } else {
                    let mut request =
                        InferenceRequest::new(1, width, height, rgb8.clone(), MAX_OUTPUT_TOKENS)
                            .expect("request");
                    if let Some((p, w)) = sampling {
                        request = request
                            .with_retry_sampling(RetrySampling::new(p, w).expect("sampling"));
                    }
                    if let Some(tokens) = grid_override {
                        request = request.with_image_tokens_override(tokens);
                    }
                    if let Some(s) = suffix {
                        request = request.with_prompt_suffix(s.to_owned());
                    }
                    let response = runtime
                        .generate_with_progress(
                            request,
                            &ocrx_core::CancellationToken::new(),
                            &mut |_| {},
                        )
                        .expect("generate");
                    (
                        response.finish_reason.clone(),
                        !response.raw_output.trim().is_empty(),
                        response.raw_output.contains("<table"),
                        response.raw_output.clone(),
                        None,
                    )
                };
                let wall_ms = started.elapsed().as_millis();
                let (escape, degenerated) = classify(nonempty, &termination, has_table);

                let raw_file = format!("{arm}_{param}_{}_a{attempt_no}.txt", page.page_id);
                std::fs::write(out_dir.join("raw").join(&raw_file), &raw_text).expect("raw write");

                let record = EscapeRecord {
                    schema_version: 1,
                    run_id: run_id.clone(),
                    replicate,
                    candidate_arm: arm.clone(),
                    param_id: param.clone(),
                    page_id: page.page_id.clone(),
                    official_image_key_stem: page.key_stem.clone(),
                    attempt: attempt_no,
                    input_sha256: input_sha256.clone(),
                    rgb8_len: rgb8.len(),
                    rgb8_sha256: ocrx_core::sha256(&rgb8),
                    render_audit: format!(
                        "dpi={render_dpi};rendered={width}x{height};budget_fit={PIXEL_BUDGET};bands={band_count:?}"
                    ),
                    dpi: render_dpi,
                    perturbed_ratio,
                    image_tokens_override: grid_override,
                    retry_sampling: sampling,
                    thinking_effective: false,
                    base_prompt_sha256: base_prompt_sha.clone(),
                    final_prompt_sha256: ocrx_core::sha256(final_prompt.as_bytes()),
                    prompt_sha256: ocrx_core::sha256(final_prompt.as_bytes()),
                    termination: termination.clone(),
                    degenerated,
                    raw_ref: format!("raw/{raw_file}"),
                    wall_time_ms: wall_ms,
                    escape,
                    nonempty,
                    has_table,
                    per_key_teds: serde_json::Value::Null,
                    status: "run",
                };
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&sink)
                    .expect("escape sink");
                writeln!(file, "{}", serde_json::to_string(&record).unwrap())
                    .expect("record write");
                println!(
                    "ESCAPE arm={arm} param={param} page={} attempt={attempt_no} bands={band_count:?} \
                 finish={termination} raw_len={} escape={escape} wall_ms={wall_ms}",
                    page.page_id,
                    raw_text.len(),
                );
            }
        }
    }
    println!("DONE sink={}", sink.display());
}

// ---------------------------------------------------------------------------
// Un-gated unit tests (pure logic)
// ---------------------------------------------------------------------------

#[test]
fn prompt_construction_rule_is_base_newline_suffix() {
    assert_eq!(final_prompt(None), BASE_PROMPT);
    assert_eq!(final_prompt(Some("x")), format!("{BASE_PROMPT}\nx"));
    assert_eq!(
        ocrx_core::sha256(final_prompt(Some("x")).as_bytes()).len(),
        64
    );
}

#[test]
fn classify_marks_empty_and_loop_degenerated_and_table_escape() {
    let (escape, degenerated) = classify(true, "eos", true);
    assert!(escape && !degenerated);
    let (escape, degenerated) = classify(false, "eos", false);
    assert!(!escape && degenerated);
    let (escape, degenerated) = classify(true, "repetition_loop", true);
    assert!(!escape);
    assert!(degenerated);
}

#[test]
fn band_detector_finds_two_columns_on_synthetic_page() {
    let width = 600_u32;
    let height = 400_u32;
    let mut rgb = vec![255_u8; (width * height * 3) as usize];
    for (x0, x1) in [(60, 200), (380, 520)] {
        for y in 20..380 {
            for x in x0..x1 {
                let base = ((y * width + x) * 3) as usize;
                rgb[base] = 0;
                rgb[base + 1] = 0;
                rgb[base + 2] = 0;
            }
        }
    }
    let bands = detect_column_bands(width, height, &rgb).expect("two columns");
    assert_eq!(bands.len(), 2);
}

#[test]
fn band_detector_uniform_page_returns_none() {
    let width = 600_u32;
    let height = 400_u32;
    let rgb = vec![255_u8; (width * height * 3) as usize];
    assert_eq!(detect_column_bands(width, height, &rgb), None);
}

#[test]
fn combo_configs_apply_both_perturbations_at_the_application_layer() {
    // BLK-3 regression: the C6 combos must carry BOTH declared perturbations
    // through the render/decode layers — resolution alone is not enough.
    let combo_dpi = Some(SpikeConfig::ComboSamplingDpi(1_150, 64, 200));
    assert_eq!(render_dpi_for(combo_dpi.as_ref()), 200);
    assert_eq!(sampling_for(combo_dpi.as_ref()), Some((1_150, 64)));
    assert_eq!(ratio_for(combo_dpi.as_ref()), None);

    let combo_ratio = Some(SpikeConfig::ComboSamplingRatio(1_300, 64, 1, 2));
    assert_eq!(render_dpi_for(combo_ratio.as_ref()), 300);
    assert_eq!(sampling_for(combo_ratio.as_ref()), Some((1_300, 64)));
    assert_eq!(ratio_for(combo_ratio.as_ref()), Some((1, 2)));

    // Single arms keep their single perturbation.
    let c3a = Some(SpikeConfig::Ratio(3, 4));
    assert_eq!(ratio_for(c3a.as_ref()), Some((3, 4)));
    assert_eq!(sampling_for(c3a.as_ref()), None);
    let c3b = Some(SpikeConfig::Dpi(150));
    assert_eq!(render_dpi_for(c3b.as_ref()), 150);
    assert_eq!(ratio_for(c3b.as_ref()), None);
}

#[test]
fn resolve_config_routes_all_four_arms_and_combos() {
    let manifest: serde_json::Value = serde_json::json!({
        "frozen_configs": [
            {"arm": "C1", "param_id": "p1150w64", "repeat_penalty_milli": 1150, "penalty_window": 64},
            {"arm": "C3a", "param_id": "ratio_1_2", "perturbed": [1, 2]},
            {"arm": "C3b", "param_id": "dpi200", "dpi": 200},
            {"arm": "C4", "param_id": "pv1_antiempty", "suffix": "s"}
        ]
    });
    match resolve_config(&manifest, "C1", "p1150w64") {
        SpikeConfig::Sampling(p, w) => assert_eq!((p, w), (1150, 64)),
        other => panic!("{other:?}"),
    }
    match resolve_config(&manifest, "C3a", "ratio_1_2") {
        SpikeConfig::Ratio(n, d) => assert_eq!((n, d), (1, 2)),
        other => panic!("{other:?}"),
    }
    match resolve_config(&manifest, "C3b", "dpi200") {
        SpikeConfig::Dpi(d) => assert_eq!(d, 200),
        other => panic!("{other:?}"),
    }
    match resolve_config(&manifest, "C4", "pv1_antiempty") {
        SpikeConfig::Suffix(s) => assert_eq!(s, "s"),
        other => panic!("{other:?}"),
    }
    match resolve_config(&manifest, "C6", "combo_c1c3a") {
        SpikeConfig::ComboSamplingRatio(p, w, n, d) => assert_eq!((p, w, n, d), (1300, 64, 1, 2)),
        other => panic!("{other:?}"),
    }
}
