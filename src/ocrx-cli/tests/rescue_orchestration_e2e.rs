//! Real-CLI cross-model rescue orchestration E2E (review R8BLK-1).
//!
//! Exercises the compiled `ocrx` binary through the full orchestration:
//! Phase A primary scan with an injected page failure, Phase B rescue
//! subscan, page merge with `rescued_by` provenance, post-rescue
//! result.json/stdout refresh, and the final exit code. Requires
//! `OCRX_E2E_MODEL=1` plus installed ovisocr3 and paddleocr-vl quality
//! assets in the platform model cache (both faces of the injection
//! matrix, same gate as `real_scan_fault_injection.rs`).
//!
//! The refresh-failure publication path is additionally enforced at the
//! policy level by `refresh_publication_covers_every_r8blk1_path`
//! (unit): a real CLI write failure is not deterministically injectable
//! without ACL contortions, so the CLI legs here cover the full-rescue,
//! mixed-result, and subscan-hard-fail surfaces.

use std::path::{Path, PathBuf};
use std::process::Command;

use ocrx_output::checkpoint_v6::{CheckpointFile, read_any};

fn require_real_model() {
    assert_eq!(
        std::env::var("OCRX_E2E_MODEL").ok().as_deref(),
        Some("1"),
        "enable with OCRX_E2E_MODEL=1, installed ovisocr3+paddleocr-vl quality assets, and PDFium"
    );
}

fn pdfium_dir() -> PathBuf {
    let library_name = if cfg!(target_os = "windows") {
        "pdfium.dll"
    } else {
        "libpdfium.dylib"
    };
    let dir = std::env::var_os("OCRX_PDFIUM_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vendor/pdfium/bin")
        });
    assert!(
        dir.join(library_name).is_file(),
        "PDFium runtime not present at {}",
        dir.display()
    );
    dir.canonicalize()
        .expect("PDFium dir should be canonicalizable")
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../benchmarks/fixtures/pdf")
        .join(name)
}

/// One real rescue-orchestrated scan: `ocrx scan <input> --pdf-mode ocr
/// --model ovisocr3 --rescue-model <rescue>` with `pages` selected and the
/// inference-failure injection set to `injected_page` (the rescue subscan
/// strips injection knobs, so Phase B runs clean). Returns the exit code,
/// the JSON-mode stdout, the on-disk result.json, and the doc output dir.
fn run_rescue_scan(
    tag: &str,
    input: &Path,
    pages: &str,
    injected_page: Option<&str>,
    rescue_model: &str,
) -> (i32, String, String, PathBuf) {
    require_real_model();
    let output_dir =
        std::env::temp_dir().join(format!("ocrx-rescue-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&output_dir);

    let input_spelling = input.to_str().unwrap().to_owned();
    let output_spelling = output_dir.to_str().unwrap().to_owned();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ocrx"));
    command
        .args([
            "scan",
            &input_spelling,
            "--output-dir",
            &output_spelling,
            "--pages",
            pages,
            // Force the OCR queue: the injection hooks live there and the
            // fixture's native text layer would otherwise bypass the model.
            "--pdf-mode",
            "ocr",
            "--model",
            "ovisocr3",
            "--rescue-model",
            rescue_model,
            "--offline",
            "--non-interactive",
            "--progress",
            "off",
            "--log-level",
            "warn",
            "--report",
            "json",
        ])
        .env("OCRX_PDFIUM_LIBRARY", pdfium_dir());
    if let Some(page) = injected_page {
        command.env("OCRX_E2E_INJECT_INFERENCE_FAIL_PAGE", page);
    }
    let child = command.output().expect("ocrx binary should run");
    let code = child.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&child.stdout).into_owned();
    let result = std::fs::read_to_string(output_dir.join("result.json")).unwrap_or_default();
    (code, stdout, result, output_dir)
}

fn merged_rescued_by(doc_dir: &Path, page: u32) -> Option<String> {
    match read_any(doc_dir.join(format!("page-{page:04}.checkpoint"))) {
        Ok(CheckpointFile::V6(checkpoint)) => checkpoint.rescued_by,
        _ => None,
    }
}

#[test]
#[ignore = "set OCRX_E2E_MODEL=1 with installed ovisocr3+paddleocr-vl quality assets and PDFium"]
fn full_rescue_publishes_success_across_stdout_result_and_exit() {
    // Phase A: the injected inference failure leaves page 1 failed
    // (exit 10 partial). Phase B: the paddleocr-vl subscan decodes the
    // page cleanly, the merge stamps rescued_by, the recount is clean —
    // exit 0, stdout AND result.json both say success with matching
    // counters.
    let (code, stdout, result, dir) = run_rescue_scan(
        "full",
        &fixture("normal-1-page.pdf"),
        "1",
        Some("1"),
        "paddleocr-vl",
    );
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(
        stdout.contains("\"status\":\"success\""),
        "stdout must publish the post-rescue success: {stdout}"
    );
    assert!(
        !stdout.contains("\"status\":\"partial\""),
        "stale pre-rescue entry must not survive: {stdout}"
    );
    assert!(
        result.contains("\"failed\":0") && result.contains("\"completed\":1"),
        "result.json must carry the post-rescue counters: {result}"
    );
    assert_eq!(
        merged_rescued_by(&dir, 1).as_deref(),
        Some("paddleocr-vl@region-rescue-v1"),
        "merged page must carry rescue provenance"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "set OCRX_E2E_MODEL=1 with installed ovisocr3 quality assets and PDFium"]
fn mixed_result_with_hard_failed_subscan_keeps_all_surfaces_partial() {
    // Two pages: page 2 succeeds under Phase A, page 1's injected failure
    // survives. The rescue model does not exist, so the Phase B subscan
    // hard-fails (not exit 0/10): the page stays failed, and exit, stdout
    // and result.json all keep the consistent pre-rescue partial state —
    // no premature exit-0, no success stdout beside a partial disk.
    let (code, stdout, result, dir) = run_rescue_scan(
        "mixed",
        &fixture("complex-20-pages.pdf"),
        "1,2",
        Some("1"),
        "no-such-rescue-model",
    );
    assert_eq!(code, 10, "stdout: {stdout}");
    assert!(
        stdout.contains("\"status\":\"partial\""),
        "stdout must keep the partial entry: {stdout}"
    );
    assert!(
        result.contains("\"failed\":1") && result.contains("\"completed\":1"),
        "result.json must keep the mixed counters: {result}"
    );
    assert!(
        !stdout.contains("\"status\":\"success\""),
        "no success may be published for a still-partial document: {stdout}"
    );
    assert_eq!(
        merged_rescued_by(&dir, 1),
        None,
        "a hard-failed subscan must not stamp provenance"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
