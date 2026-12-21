//! Cross-model rescue orchestration (design:
//! docs/develop/cross-model-rescue-orchestration-design-2026-12-15.md).
//!
//! Phase A (the primary scan) has completed; documents that finished
//! `partial` (exit 10 — degenerated/truncated/thin pages that the primary
//! model's own ladder and region rescue could not recover) are re-scanned
//! by the rescue model (a subprocess of this binary with
//! `--model <rescue> --pages <failed>`), and the rescued page outputs are
//! merged page-level back into the primary scan: page md/png/json replaced,
//! checkpoint re-committed `Complete` with `rescued_by`, document.md
//! re-merged without the incomplete marker, scan-summary statuses
//! refreshed.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// One document's rescue plan/result.
struct DocumentRescue {
    input: String,
    output_dir: PathBuf,
    failed_pages: Vec<u32>,
    rescued: bool,
}

/// The rescue identity written into merged checkpoints.
#[must_use]
pub fn rescued_by_identity(rescue_model: &str) -> String {
    format!("{}@{}", rescue_model, "region-rescue-v1")
}

/// Reads the scan-summary, re-scans failed pages with `rescue_model`,
/// merges successful rescues back, and rewrites the summary. Returns
/// (attempted, rescued) page counts.
///
/// # Errors
///
/// Summary/IO failures (the caller degrades to the primary scan results
/// with a warning — the rescue phase never worsens the outcome).
pub struct RescuePhaseReport {
    pub attempted: u32,
    pub rescued: u32,
    /// Output dirs of documents that were successfully merged.
    pub rescued_doc_dirs: Vec<PathBuf>,
    /// Per-document outcome for report refresh.
    pub docs: Vec<DocRescueReport>,
}

/// One document's rescue outcome.
#[derive(Debug)]
pub struct DocRescueReport {
    pub input: String,
    pub output_dir: PathBuf,
    pub merged_pages: Vec<u32>,
    pub still_failed_pages: Vec<u32>,
}

pub fn run_rescue_phase(
    root: &Path,
    rescue_model: &str,
    primary_model: &str,
    dpi: Option<u32>,
    offline: bool,
    docs: &[(String, PathBuf)],
) -> std::io::Result<RescuePhaseReport> {
    if rescue_model == primary_model {
        return Ok(RescuePhaseReport {
            attempted: 0,
            rescued: 0,
            rescued_doc_dirs: Vec::new(),
            docs: Vec::new(),
        });
    }
    let mut plans: Vec<DocumentRescue> = Vec::new();
    for (input, output_dir) in docs {
        let failed_pages = failed_pages(output_dir);
        if failed_pages.is_empty() {
            continue;
        }
        plans.push(DocumentRescue {
            input: input.clone(),
            output_dir: output_dir.clone(),
            failed_pages,
            rescued: false,
        });
    }
    if plans.is_empty() {
        return Ok(RescuePhaseReport {
            attempted: 0,
            rescued: 0,
            rescued_doc_dirs: Vec::new(),
            docs: Vec::new(),
        });
    }

    let exe = std::env::current_exe()?;
    let mut attempted = 0_u32;
    let mut rescued = 0_u32;
    let mut rescued_doc_dirs = Vec::new();
    let mut doc_reports: Vec<DocRescueReport> = Vec::new();
    for plan in &mut plans {
        attempted += plan.failed_pages.len() as u32;
        let doc_name = plan
            .output_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "doc".into());
        let rescue_dir = root
            .join(format!("rescue-{rescue_model}"))
            .join(doc_name.as_str());
        let pages = plan
            .failed_pages
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut command = Command::new(&exe);
        command
            .arg("scan")
            .arg(&plan.input)
            .arg("-o")
            .arg(&rescue_dir)
            .arg("--model")
            .arg(rescue_model)
            .arg("--pages")
            .arg(pages)
            .arg("--non-interactive")
            .arg("--progress")
            .arg("off")
            .arg("--log-level")
            .arg("warn");
        // Fault-injection knobs (the OCRX_E2E_INJECT_* test seams) must not
        // cross the orchestration boundary: a rescue subscan that inherits
        // the primary's injected faults would fail the same pages and the
        // rescue phase could never rescue anything under test.
        for (name, _) in std::env::vars() {
            if name.starts_with("OCRX_E2E_INJECT_") {
                command.env_remove(&name);
            }
        }
        if let Some(dpi) = dpi {
            command.arg("--dpi").arg(dpi.to_string());
        }
        if offline {
            command.arg("--offline");
        }
        let status = command.status()?;
        // Exit 10 = partial: some requested pages rescued, others not —
        // merge the successes and keep the failures in still_failed.
        // Other non-zero codes (3/130) mean the subscan itself failed —
        // skip the merge but keep the doc partial.
        if !status.success() && status.code() != Some(10) {
            // Subscan hard-failed: all requested pages remain failed.
            doc_reports.push(DocRescueReport {
                input: plan.input.clone(),
                output_dir: plan.output_dir.clone(),
                merged_pages: Vec::new(),
                still_failed_pages: plan.failed_pages.clone(),
            });
            continue;
        }
        let merged_pages = merge_rescued_pages(
            &plan.output_dir,
            &rescue_dir,
            rescue_model,
            &plan.failed_pages,
        )?;
        rescued += merged_pages.len() as u32;
        let still_failed_pages: Vec<u32> = plan
            .failed_pages
            .iter()
            .filter(|page| !merged_pages.contains(page))
            .copied()
            .collect();
        if still_failed_pages.is_empty() {
            rescued_doc_dirs.push(plan.output_dir.clone());
        }
        doc_reports.push(DocRescueReport {
            input: plan.input.clone(),
            output_dir: plan.output_dir.clone(),
            merged_pages,
            still_failed_pages,
        });
    }

    // Refresh scan-summary statuses for rescued documents.
    if rescued > 0 {
        let summary_path = root.join("scan-summary.json");
        if let Ok(text) = std::fs::read_to_string(&summary_path) {
            if let Ok(mut summary) = serde_json::from_str::<Value>(&text) {
                let rescued_dirs: Vec<String> = rescued_doc_dirs
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                if let Some(docs) = summary.get_mut("documents").and_then(Value::as_array_mut) {
                    for doc in docs {
                        let dir = doc.get("output_dir").and_then(Value::as_str).unwrap_or("");
                        if rescued_dirs
                            .iter()
                            .any(|d| dir.ends_with(d.as_str()) || d.ends_with(dir))
                        {
                            doc["status"] = Value::String("success".into());
                            doc["exit_code"] = Value::from(0);
                        }
                    }
                }
                summary["rescue_pages_attempted"] = Value::from(attempted);
                summary["rescue_pages_rescued"] = Value::from(rescued);
                summary["rescue_model"] = Value::String(rescue_model.to_owned());
                ocrx_output::atomic_write(summary_path, serde_json::to_vec(&summary)?.as_slice())?;
            }
        }
    }
    Ok(RescuePhaseReport {
        attempted,
        rescued,
        rescued_doc_dirs,
        docs: doc_reports,
    })
}

/// Failed page numbers of one primary document: checkpoints whose
/// `truncated` or `degenerated` flags are set.
/// Recomputes page counters from the primary doc dir's checkpoints — used
/// to refresh result.json after a rescue merge.
pub fn recount_document(doc_dir: &Path) -> std::io::Result<DocumentCounters> {
    let mut counters = DocumentCounters::default();
    let entries = std::fs::read_dir(doc_dir)?;
    let mut checkpoint_count = 0_u32;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(page) = parse_page_artifact_number(&name) else {
            continue;
        };
        let _ = page;
        if !name.ends_with(".checkpoint") {
            continue;
        }
        checkpoint_count += 1;
        let Ok(ocrx_output::checkpoint_v6::CheckpointFile::V6(checkpoint)) =
            ocrx_output::checkpoint_v6::read_any(entry.path())
        else {
            continue;
        };
        if checkpoint.status == ocrx_output::checkpoint_v6::V6Status::Complete {
            counters.completed += 1;
        } else {
            counters.failed += 1;
        }
        if checkpoint.truncated {
            counters.truncated += 1;
        }
        if checkpoint.degenerated {
            counters.degenerated += 1;
        }
    }
    // Selected pages that never committed a checkpoint (render/recognize
    // exceptions abort pre-commit) count as failed and stay in the total —
    // otherwise a document whose remaining failures are all pre-commit
    // would recount as clean and earn an undeserved success.
    counters.total = expected_page_total(doc_dir, checkpoint_count);
    let committed = counters.completed + counters.failed;
    counters.failed += counters.total.saturating_sub(committed);
    Ok(counters)
}

/// Per-document page counters recomputed from checkpoints.
#[derive(Debug, Default, Clone)]
pub struct DocumentCounters {
    pub total: u32,
    pub completed: u32,
    pub failed: u32,
    pub truncated: u32,
    pub degenerated: u32,
}

/// Parses `page-NNNN.<ext>` (and bare `page-NNNN`) into the page number.
///
/// The previous per-site idiom — `strip_prefix("page-")` then
/// `split('-').next()` — never matched anything: the remainder of
/// `page-0001.checkpoint` is `0001.checkpoint`, whose first dash-split
/// part does not parse as u32, so every rescue candidate/merge/count
/// lookup silently returned an empty set. This helper is the single
/// parser for the artifact-name shape.
fn parse_page_artifact_number(name: &str) -> Option<u32> {
    name.strip_prefix("page-")?.split('.').next()?.parse().ok()
}

/// Expected page count of one primary document, read from its
/// result.json (`pages.total`). Fallback: the checkpoint count (the
/// result.json may be absent for infra-failed documents).
fn expected_page_total(doc_dir: &Path, checkpoint_count: u32) -> u32 {
    let Ok(text) = std::fs::read_to_string(doc_dir.join("result.json")) else {
        return checkpoint_count;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return checkpoint_count;
    };
    value
        .pointer("/pages/total")
        .and_then(Value::as_u64)
        .map(|total| total.min(u32::MAX as u64) as u32)
        .unwrap_or(checkpoint_count)
}

/// Failed page numbers of one primary document. Two candidate classes,
/// matching how the page state machine commits:
/// - checkpoints that are not a clean `Complete` (truncation/degeneration
///   flags, pending statuses) — decode finished but flagged;
/// - selected pages with NO checkpoint at all — render/recognize
///   exceptions abort before the first commit, so the expected page set
///   comes from result.json's `pages.total`.
fn failed_pages(primary_doc_dir: &Path) -> Vec<u32> {
    let mut pages = Vec::new();
    let entries = match std::fs::read_dir(primary_doc_dir) {
        Ok(entries) => entries,
        Err(_) => return pages,
    };
    let mut checkpoint_pages = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(page) = parse_page_artifact_number(&name) else {
            continue;
        };
        if !name.ends_with(".checkpoint") {
            continue;
        }
        checkpoint_pages.push(page);
        let Ok(file) = ocrx_output::checkpoint_v6::read_any(entry.path()) else {
            continue;
        };
        if let ocrx_output::checkpoint_v6::CheckpointFile::V6(checkpoint) = file {
            // R8BLK-1: the rescue candidate set matches the recount's
            // `failed` counter — every checkpoint that is not a clean
            // Complete, plus Complete pages still carrying the truncation/
            // degeneration flags.
            if checkpoint.status != ocrx_output::checkpoint_v6::V6Status::Complete
                || checkpoint.truncated
                || checkpoint.degenerated
            {
                pages.push(page);
            }
        }
    }
    // Selected pages that never committed a checkpoint: the render/
    // recognize exception class. Without this, a document whose failures
    // all aborted pre-commit would look clean to the rescue phase.
    let total = expected_page_total(primary_doc_dir, checkpoint_pages.len() as u32);
    for page in 1..=total {
        if !checkpoint_pages.contains(&page) {
            pages.push(page);
        }
    }
    pages.sort_unstable();
    pages.dedup();
    pages
}

/// Merges rescued pages back into the primary document dir. Returns the
/// page numbers actually merged — only pages whose rescue checkpoint is
/// `Complete`, un-flagged, and whose markdown is non-empty.
fn merge_rescued_pages(
    primary_doc_dir: &Path,
    rescue_doc_dir: &Path,
    rescue_model: &str,
    requested_pages: &[u32],
) -> std::io::Result<Vec<u32>> {
    let mut merged_pages: Vec<u32> = Vec::new();
    let entries = std::fs::read_dir(rescue_doc_dir)?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(page) = parse_page_artifact_number(&name) else {
            continue;
        };
        if !requested_pages.contains(&page) || merged_pages.contains(&page) {
            continue;
        }
        let stem = format!("page-{page:04}");
        let rescue_md = rescue_doc_dir.join(format!("{stem}.md"));
        if !rescue_md.exists() {
            continue;
        }
        let markdown = std::fs::read_to_string(&rescue_md)?;
        if markdown.trim().is_empty() {
            continue;
        }
        let png = std::fs::read(rescue_doc_dir.join("images").join(format!("{stem}.png")))
            .unwrap_or_default();
        let page_json = std::fs::read_to_string(rescue_doc_dir.join(format!("{stem}.json")))
            .unwrap_or_default();
        // Start from the RESCUE checkpoint (this page's real identity under
        // the rescue model). Only genuinely complete, un-flagged rescues
        // merge — partial/flagged rescue output keeps the primary result.
        let mut checkpoint = match ocrx_output::checkpoint_v6::read_any(
            rescue_doc_dir.join(format!("{stem}.checkpoint")),
        ) {
            Ok(ocrx_output::checkpoint_v6::CheckpointFile::V6(checkpoint)) => checkpoint,
            _ => continue,
        };
        if checkpoint.status != ocrx_output::checkpoint_v6::V6Status::Complete
            || checkpoint.truncated
            || checkpoint.degenerated
        {
            continue;
        }
        checkpoint.rescued_by = Some(rescued_by_identity(rescue_model));
        ocrx_output::checkpoint_v6::commit_page_v6(
            primary_doc_dir,
            page,
            &png,
            &markdown,
            &page_json,
            &checkpoint,
        )?;
        merged_pages.push(page);
    }
    if !merged_pages.is_empty() {
        rebuild_document_markdown(primary_doc_dir)?;
    }
    Ok(merged_pages)
}

/// Re-merges `document.md` from the page files (complete pages drop the
/// incomplete marker automatically — it lives in the checkpoint).
fn rebuild_document_markdown(doc_dir: &Path) -> std::io::Result<()> {
    let mut page_numbers: Vec<u32> = std::fs::read_dir(doc_dir)?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("page-") && name.ends_with(".checkpoint")
        })
        .filter_map(|entry| parse_page_artifact_number(&entry.file_name().to_string_lossy()))
        .collect();
    page_numbers.sort_unstable();
    page_numbers.dedup();
    if page_numbers.is_empty() {
        return Ok(());
    }
    let pages = ocrx_output::collect_page_markdowns(doc_dir, &page_numbers)?;
    ocrx_output::finalize_document(doc_dir, pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_output::checkpoint_v6::{CheckpointFile, V6Checkpoint, V6Status, commit_page_v6};
    use ocrx_output::compatibility::{PdfIdentity, ScanCompatibility, ScanRoute};

    fn compatibility() -> ScanCompatibility {
        ScanCompatibility::native_or_empty(
            "test-input-sha",
            ScanRoute::NativeText,
            PdfIdentity {
                pdf_mode: "auto".to_owned(),
                quality_tier: "l2".to_owned(),
                classifier_version: "test".to_owned(),
                extractor_version: "test".to_owned(),
                platform: "test".to_owned(),
            },
        )
    }

    fn checkpoint(page: u32, status: V6Status, truncated: bool, degenerated: bool) -> V6Checkpoint {
        V6Checkpoint {
            page_number: page,
            status,
            compatibility: compatibility(),
            output_sha256: String::new(),
            truncated,
            degenerated,
            attempts: 1,
            raw: None,
            warnings: Vec::new(),
            think_blocks_stripped: 0,
            audit: None,
            rescued_by: None,
        }
    }

    #[test]
    fn failed_pages_matches_the_recount_failed_counter_r8blk1() {
        use ocrx_output::checkpoint_v6::write_v6;
        let dir =
            std::env::temp_dir().join(format!("ocrx-rescue-failed-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Page 1: hard failure (not Complete, no flags) — the R8BLK-1 fix
        // target: it IS a rescue candidate and IS counted by recount.
        // write_v6 directly: commit_page_v6 forces Complete (it commits
        // successful pages only).
        write_v6(
            dir.join("page-0001.checkpoint"),
            &checkpoint(1, V6Status::PendingOcr, false, false),
        )
        .unwrap();
        // Page 2: complete but truncated-flagged — rescue candidate.
        write_v6(
            dir.join("page-0002.checkpoint"),
            &checkpoint(2, V6Status::Complete, true, false),
        )
        .unwrap();
        // Page 3: clean complete — NOT a candidate.
        write_v6(
            dir.join("page-0003.checkpoint"),
            &checkpoint(3, V6Status::Complete, false, false),
        )
        .unwrap();
        // Page 4: NO checkpoint at all — the render/recognize exception
        // class (aborted pre-commit). result.json says the document has 4
        // pages, so page 4 is a candidate and recounts as failed.
        std::fs::write(
            dir.join("result.json"),
            r#"{"pages":{"total":4,"completed":2,"failed":2}}"#,
        )
        .unwrap();
        let pages = failed_pages(&dir);
        assert_eq!(pages, vec![1, 2, 4]);
        let counters = recount_document(&dir).unwrap();
        assert_eq!(counters.total, 4);
        assert_eq!(counters.completed, 2);
        assert_eq!(counters.failed, 2);
        assert_eq!(counters.truncated, 1);
        // The hard-failed checkpoint reads back as a v6 checkpoint whose
        // status is not Complete (the recount "failed" bucket).
        assert!(matches!(
            ocrx_output::checkpoint_v6::read_any(dir.join("page-0001.checkpoint")),
            Ok(CheckpointFile::V6(ref cp)) if cp.status != V6Status::Complete
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_rescued_pages_stamps_provenance_and_skips_flagged_rescues() {
        let root = std::env::temp_dir().join(format!("ocrx-rescue-merge-{}", std::process::id()));
        let primary = root.join("primary");
        let rescue = root.join("rescue");
        let _ = std::fs::remove_dir_all(&root);
        for dir in [&primary, &rescue] {
            std::fs::create_dir_all(&dir).unwrap();
        }
        // Primary: page 1 truncated-complete (candidate), page 2 clean.
        commit_page_v6(
            &primary,
            1,
            b"",
            "# primary p1",
            "{}",
            &checkpoint(1, V6Status::Complete, true, false),
        )
        .unwrap();
        commit_page_v6(
            &primary,
            2,
            b"",
            "# primary p2",
            "{}",
            &checkpoint(2, V6Status::Complete, false, false),
        )
        .unwrap();
        // Rescue side: page 1 clean (merges), page 2 truncated (skipped).
        commit_page_v6(
            &rescue,
            1,
            b"",
            "# rescued p1",
            "{}",
            &checkpoint(1, V6Status::Complete, false, false),
        )
        .unwrap();
        commit_page_v6(
            &rescue,
            2,
            b"",
            "# rescued p2",
            "{}",
            &checkpoint(2, V6Status::Complete, true, false),
        )
        .unwrap();
        let merged = merge_rescued_pages(&primary, &rescue, "paddleocr-vl", &[1, 2]).unwrap();
        assert_eq!(merged, vec![1]);
        let merged_checkpoint =
            match ocrx_output::checkpoint_v6::read_any(primary.join("page-0001.checkpoint"))
                .unwrap()
            {
                CheckpointFile::V6(checkpoint) => checkpoint,
                other => panic!("expected v6 checkpoint, got {other:?}"),
            };
        assert_eq!(
            merged_checkpoint.rescued_by.as_deref(),
            Some("paddleocr-vl@region-rescue-v1")
        );
        assert!(!merged_checkpoint.truncated);
        assert_eq!(
            std::fs::read_to_string(primary.join("page-0001.md"))
                .unwrap()
                .trim_end(),
            "# rescued p1"
        );
        // The untouched page keeps its identity.
        let untouched =
            match ocrx_output::checkpoint_v6::read_any(primary.join("page-0002.checkpoint"))
                .unwrap()
            {
                CheckpointFile::V6(checkpoint) => checkpoint,
                other => panic!("expected v6 checkpoint, got {other:?}"),
            };
        assert!(untouched.rescued_by.is_none());
        assert!(!untouched.truncated);
        // document.md was re-merged without the incomplete marker.
        let document = std::fs::read_to_string(primary.join("document.md")).unwrap();
        assert!(document.contains("# rescued p1"));
        assert!(document.contains("# primary p2"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
