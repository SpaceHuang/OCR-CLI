//! Resume plan and the two-phase OCR reuse protocol (plan §6.3 step 3/5,
//! T055; RBLK-2/4/6/7/8).
//!
//! Phase 1 (pre-compare) is a zero-load fast path over
//! [`ocrx_output::ocr_pre_compare`] with the read-only static identity; it
//! only decides whether prepare can be skipped. Phase 2 (final compare) is
//! authoritative and runs only when this document still has pages to
//! decode: the candidate pages are re-checked against the identity of the
//! session about to decode them.

use std::path::Path;

use ocrx_inference_api::{InferenceIdentity, StaticInferenceIdentity};
use ocrx_output::{
    CheckpointFile, PdfIdentity, ScanCompatibility, ScanOcrSide, ScanRoute, V5Disposition,
    V6Checkpoint, V6Status, artifacts_intact, ocr_final_compare, ocr_pre_compare,
};

/// What the resume planner decided for one checkpoint on disk.
#[derive(Debug, Clone, PartialEq)]
pub enum PageDisposition {
    /// Committed artifact reuse (identity-compatible and intact).
    Reuse {
        think_blocks_stripped: u32,
        truncated: bool,
        warnings: Vec<String>,
    },
    /// Recoverable pending OCR (re-queued; executed under a fresh v6
    /// identity later).
    PendingOcr,
    /// Reprocess: identity mismatch, artifact damage, degeneration, or an
    /// unmappable legacy format.
    Reprocess { reason: &'static str },
}

/// Resume inputs shared by every classification call for one document.
#[derive(Debug, Clone)]
pub struct ResumeContext<'a> {
    pub input_sha256: &'a str,
    pub pdf: &'a PdfIdentity,
    pub side: &'a ScanOcrSide,
    /// The static identity (prepare-free); `None` when the caller has no
    /// service at all (pure native-only runs).
    pub statik: Option<&'a StaticInferenceIdentity>,
    /// The identity of the session about to decode this document's pending
    /// pages; `None` until prepare succeeded.
    pub session_identity: Option<&'a InferenceIdentity>,
    /// Whether this document still has pages that will be decoded (RBLK-8:
    /// the final comparison applies only then).
    pub has_pending_decode: bool,
}

/// Classifies one checkpoint file for resume (T055).
#[must_use]
pub fn classify(
    file: &CheckpointFile,
    root: &Path,
    context: &ResumeContext<'_>,
) -> PageDisposition {
    match file {
        CheckpointFile::LegacyUnsupported { .. } => PageDisposition::Reprocess {
            reason: "unsupported checkpoint version",
        },
        CheckpointFile::V5(disposition) => classify_v5(disposition, root, context),
        CheckpointFile::V6(checkpoint) => classify_v6(checkpoint, root, context),
    }
}

fn classify_v5(
    disposition: &V5Disposition,
    root: &Path,
    context: &ResumeContext<'_>,
) -> PageDisposition {
    match disposition {
        V5Disposition::Reprocess { reason, .. } => PageDisposition::Reprocess { reason },
        V5Disposition::Complete(checkpoint) => classify_v6_complete(checkpoint, root, context),
        V5Disposition::PendingOcr(checkpoint) => {
            // Pending pages are recoverable when the public PDF identity is
            // compatible; execution happens under the fresh v6 identity.
            if checkpoint
                .compatibility
                .matches_native(&expected_compat(context))
            {
                PageDisposition::PendingOcr
            } else {
                PageDisposition::Reprocess {
                    reason: "v5 pending identity mismatch",
                }
            }
        }
    }
}

fn expected_compat(context: &ResumeContext<'_>) -> ScanCompatibility {
    ScanCompatibility::native_or_empty(
        context.input_sha256,
        ScanRoute::NativeText,
        context.pdf.clone(),
    )
}

fn classify_v6(
    checkpoint: &V6Checkpoint,
    root: &Path,
    context: &ResumeContext<'_>,
) -> PageDisposition {
    match checkpoint.status {
        V6Status::PendingOcr => {
            if checkpoint
                .compatibility
                .matches_native(&expected_compat(context))
            {
                PageDisposition::PendingOcr
            } else {
                PageDisposition::Reprocess {
                    reason: "pending identity mismatch",
                }
            }
        }
        V6Status::Complete => classify_v6_complete(checkpoint, root, context),
    }
}

fn classify_v6_complete(
    checkpoint: &V6Checkpoint,
    root: &Path,
    context: &ResumeContext<'_>,
) -> PageDisposition {
    // Cross-model rescue provenance (design 2026-12-15 §3.3): a Complete
    // rescued page was produced by the rescue model — the primary model's
    // static/final identity WILL mismatch by construction, so this check
    // must run BEFORE any identity phase (a misplacement after the static
    // pre-compare would reprocess every rescued page). Only the artifact
    // integrity gate applies: the merge contract guarantees the rescued
    // output is reused verbatim (zero re-decode), never overwritten by a
    // fresh primary-model attempt.
    if checkpoint.rescued_by.is_some() {
        // Input/PDF identity still applies: the rescue model produced the
        // content, but the input document itself must not have changed.
        let input_ok = checkpoint.compatibility.input_sha256 == context.input_sha256;
        let pdf_ok = checkpoint.compatibility.pdf == *context.pdf;
        if !input_ok || !pdf_ok {
            return PageDisposition::Reprocess {
                reason: "rescued page input/PDF identity mismatch",
            };
        }
        if !artifacts_intact(checkpoint, root) {
            return PageDisposition::Reprocess {
                reason: "damaged rescued artifacts",
            };
        }
        return PageDisposition::Reuse {
            think_blocks_stripped: checkpoint.think_blocks_stripped,
            truncated: false,
            warnings: checkpoint.warnings.clone(),
        };
    }
    // Degenerated pages are never reused (any identity combination).
    if checkpoint.degenerated {
        return PageDisposition::Reprocess {
            reason: "degenerated page",
        };
    }
    // Route-scoped identity check first: native/empty use the frozen
    // five-field scope; OCR pages go through the two-phase protocol.
    if checkpoint.compatibility.route != ScanRoute::Ocr {
        if checkpoint
            .compatibility
            .matches_native(&expected_compat(context))
            && artifacts_intact(checkpoint, root)
        {
            return PageDisposition::Reuse {
                think_blocks_stripped: checkpoint.think_blocks_stripped,
                truncated: checkpoint.truncated,
                warnings: checkpoint.warnings.clone(),
            };
        }
        return PageDisposition::Reprocess {
            reason: "native identity mismatch or damaged artifacts",
        };
    }
    // --- Two-phase OCR protocol ---
    let Some(statik) = context.statik else {
        return PageDisposition::Reprocess {
            reason: "no static identity for OCR pre-compare",
        };
    };
    // Phase 1: static pre-compare (zero-load fast path) + D-71 availability-flip
    // classification via stored `page-NNNN.trigger.json`.
    let stored_degraded = checkpoint
        .compatibility
        .ocr
        .as_ref()
        .and_then(|ocr| ocr.table_structure_reread.as_ref())
        .is_some_and(ocrx_output::StructureRereadIdentity::is_degraded);
    let pre_match = if stored_degraded {
        can_reuse_across_structure_availability_flip(checkpoint, root, statik, context.side)
    } else {
        ocr_pre_compare(&checkpoint.compatibility, statik, context.side)
            || can_reuse_across_structure_availability_flip(checkpoint, root, statik, context.side)
    };
    if !pre_match {
        return PageDisposition::Reprocess {
            reason: "static pre-compare failed",
        };
    }
    // Artifact integrity gate (independent of identity).
    if !artifacts_intact(checkpoint, root) {
        return PageDisposition::Reprocess {
            reason: "damaged OCR artifacts",
        };
    }
    // Phase 2: final comparison — authoritative, ONLY when this document
    // will decode pages (RBLK-8). A fully-reused document keeps the stored
    // identity as terminal: zero decoding, no session required, and a
    // shared session from an earlier document changes nothing.
    if !context.has_pending_decode {
        return PageDisposition::Reuse {
            think_blocks_stripped: checkpoint.think_blocks_stripped,
            truncated: checkpoint.truncated,
            warnings: checkpoint.warnings.clone(),
        };
    }
    match context.session_identity {
        Some(identity) => {
            if ocr_final_compare(&checkpoint.compatibility, identity) {
                PageDisposition::Reuse {
                    think_blocks_stripped: checkpoint.think_blocks_stripped,
                    truncated: checkpoint.truncated,
                    warnings: checkpoint.warnings.clone(),
                }
            } else {
                // Includes the auto-drift case: the pre-compare resolved a
                // different profile than prepare did — every inconsistent
                // candidate reprocesses, never a mixed-profile document.
                PageDisposition::Reprocess {
                    reason: "final execution identity mismatch",
                }
            }
        }
        None => PageDisposition::Reprocess {
            reason: "pending decode without a prepared session",
        },
    }
}

/// Reads the D-71 pre-reread trigger summary (`page-NNNN.trigger.json`).
/// Missing or malformed files return `None` (fail-closed -> Reprocess).
#[must_use]
pub fn stored_trigger_qualified(root: &Path, page: u32) -> Option<bool> {
    let path = root.join(format!("page-{page:04}.trigger.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("qualified").and_then(serde_json::Value::as_bool)
}

/// The base identity the availability-flip bypass may trust: every output
/// identity field the strict comparison (`scan_side_matches`) checks EXCEPT
/// the fields a structure-availability flip is allowed to vary — the
/// structure-reread identity itself, the regions generation it feeds
/// (`regions_sha256`, `layout_model_id`, `layout_model_assets_sha256`,
/// `reread_rules_generation` — the caller re-checks those per direction).
/// Everything else must be equal, the page-pipeline and table-routing
/// identities included: a pipeline switch is an output change, not an
/// availability flip, and must never ride this bypass (review BLOCK-1,
/// 2026-12-29).
fn base_ocr_matches_ignoring_structure(
    stored: &ScanCompatibility,
    statik: &StaticInferenceIdentity,
    side: &ScanOcrSide,
) -> bool {
    let Some(ocr) = &stored.ocr else {
        return false;
    };
    ocr.decode_generation == statik.decode_generation
        && ocr.decode_generation == ocr.inference.decode_generation
        && ocr.inference.model == statik.model
        && ocr.inference.runtime == statik.runtime
        && ocr.inference.adapter == statik.adapter
        && ocr.prompt_id == side.prompt_id
        && ocr.prompt_version == side.prompt_version
        && ocr.prompt_schema_version == side.prompt_schema_version
        && ocr.dpi == side.dpi
        && ocr.max_image_tokens == side.max_image_tokens
        && ocr.max_output_tokens == side.max_output_tokens
        && ocr.context_size == side.context_size
        && ocr.pixel_width_budget == side.pixel_width_budget
        && ocr.pixel_height_budget == side.pixel_height_budget
        && ocr.page_parser_version == side.page_parser_version
        && ocr.table_reread == side.table_reread
        && ocr.formula_reread == side.formula_reread
        && ocr.reread_prompt_version == side.reread_prompt_version
        && ocr.table_routing_model_id == side.table_routing_model_id
        && ocr.table_routing_assets_sha256 == side.table_routing_assets_sha256
        && ocr.table_routing_pipeline == side.table_routing_pipeline
        && ocr.page_pipeline == side.page_pipeline
}

/// D-71 availability-flip classification: when stored and current runs differ
/// only in structure-reread availability (e.g., mid-document worker death
/// `degraded{reason, from_page}` recovering to `engine`, or active <-> off),
/// non-triggered pages proven by `page-NNNN.trigger.json` (`qualified: false`)
/// have byte-identical content and may reuse, while triggered pages or pages
/// missing `trigger.json` conservatively reprocess.
fn can_reuse_across_structure_availability_flip(
    checkpoint: &V6Checkpoint,
    root: &Path,
    statik: &StaticInferenceIdentity,
    side: &ScanOcrSide,
) -> bool {
    if !base_ocr_matches_ignoring_structure(&checkpoint.compatibility, statik, side) {
        return false;
    }
    let Some(ocr) = &checkpoint.compatibility.ocr else {
        return false;
    };
    if stored_trigger_qualified(root, checkpoint.page_number) != Some(false) {
        return false;
    }
    if let Some(curr) = side.table_structure_reread.as_ref()
        && curr.availability == "engine"
    {
        // Regions/layout must not have changed across the flip (equal
        // empties = neither run pinned a regions identity).
        let same_regions = ocr.regions_sha256 == side.regions_sha256
            && ocr.layout_model_id == side.layout_model_id
            && ocr.layout_model_assets_sha256 == side.layout_model_assets_sha256;
        if !same_regions {
            return false;
        }
        return match ocr.table_structure_reread.as_ref() {
            Some(prev) => {
                (prev.availability == "degraded" || prev.availability == "unprobed")
                    && ocr.reread_rules_generation == side.reread_rules_generation
            }
            None => {
                ocr.reread_rules_generation == 0
                    && side.reread_rules_generation == crate::reread::REREAD_RULES_GENERATION
            }
        };
    }
    if side.table_structure_reread.is_none()
        && !side.table_reread
        && ocr.table_structure_reread.is_some()
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{identity, pdf_identity, side, v5_ocr_complete, v5_pending, v6_ocr};
    use ocrx_output::OcrIdentity;
    use std::path::PathBuf;

    fn context<'a>(
        statik: Option<&'a StaticInferenceIdentity>,
        session: Option<&'a InferenceIdentity>,
        has_pending: bool,
    ) -> ResumeContext<'a> {
        // The pdf/side fixtures live as OnceLock singletons for the test
        // lifetime so the borrows stay valid.
        use std::sync::OnceLock;
        static PDF: OnceLock<PdfIdentity> = OnceLock::new();
        static SIDE: OnceLock<ScanOcrSide> = OnceLock::new();
        let pdf = PDF.get_or_init(pdf_identity);
        let side = SIDE.get_or_init(side);
        ResumeContext {
            input_sha256: "hash",
            pdf,
            side,
            statik,
            session_identity: session,
            has_pending_decode: has_pending,
        }
    }

    fn v6_native(complete: bool) -> V6Checkpoint {
        let compatibility =
            ScanCompatibility::native_or_empty("hash", ScanRoute::NativeText, pdf_identity());
        V6Checkpoint {
            rescued_by: None,
            page_number: 1,
            status: if complete {
                V6Status::Complete
            } else {
                V6Status::PendingOcr
            },
            compatibility,
            output_sha256: String::new(),
            truncated: false,
            degenerated: false,
            attempts: 1,
            raw: None,
            warnings: vec![],
            think_blocks_stripped: 0,
            audit: None,
        }
    }

    fn v6_rescued(input_sha256: &str, complete: bool) -> V6Checkpoint {
        let compatibility = ScanCompatibility::ocr(
            input_sha256,
            pdf_identity(),
            OcrIdentity {
                inference: identity(),
                prompt_id: "rescue".to_owned(),
                prompt_version: "v1".to_owned(),
                prompt_schema_version: 1,
                dpi: 300,
                max_image_tokens: 2048,
                max_output_tokens: 4096,
                context_size: 8192,
                batch_depth: 1,
                decode_generation: 0,
                pixel_width_budget: 2880,
                pixel_height_budget: 2880,
                page_parser_version: String::new(),
                table_reread: false,
                formula_reread: false,
                layout_model_id: String::new(),
                layout_model_assets_sha256: String::new(),
                reread_prompt_version: String::new(),
                reread_rules_generation: 0,
                table_structure_reread: None,
                regions_sha256: String::new(),
                table_routing_model_id: String::new(),
                table_routing_assets_sha256: String::new(),
                table_routing_pipeline: String::new(),
                page_pipeline: None,
            },
        );
        V6Checkpoint {
            rescued_by: Some("paddleocr-vl@region-rescue-v1".to_owned()),
            page_number: 1,
            status: if complete {
                V6Status::Complete
            } else {
                V6Status::PendingOcr
            },
            compatibility,
            output_sha256: String::new(),
            truncated: false,
            degenerated: false,
            attempts: 1,
            raw: None,
            warnings: vec![],
            think_blocks_stripped: 0,
            audit: None,
        }
    }

    #[test]
    fn rescued_page_matching_input_reuses() {
        let root = std::env::temp_dir().join(format!("ocrx-rescue-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0001.md"), "rescued body").unwrap();
        std::fs::write(root.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = v6_rescued("hash", true);
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&root.join("page-0001.md"), &root).unwrap();
        // Rescued pages skip static/final identity entirely — no statik or
        // session identity needed.
        let disposition = classify(
            &CheckpointFile::V6(checkpoint),
            &root,
            &context(None, None, false),
        );
        assert!(matches!(disposition, PageDisposition::Reuse { .. }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rescued_page_mismatched_input_reprocesses() {
        let root = std::env::temp_dir().join(format!("ocrx-rescue-mis-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0001.md"), "rescued body").unwrap();
        std::fs::write(root.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        let checkpoint = v6_rescued("different-input-hash", true);
        let disposition = classify(
            &CheckpointFile::V6(checkpoint),
            &root,
            &context(None, None, false),
        );
        assert!(
            matches!(disposition, PageDisposition::Reprocess { .. }),
            "input_sha256 mismatch must reprocess"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_complete_reuses_when_intact() {
        let root = std::env::temp_dir().join(format!("ocrx-resume-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0001.md"), "body").unwrap();
        std::fs::write(root.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = v6_native(true);
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&root.join("page-0001.md"), &root).unwrap();
        let current = identity();
        let statik = StaticInferenceIdentity::from_execution(&current);
        // Native reuse ignores the OCR session entirely.
        let disposition = classify(
            &CheckpointFile::V6(checkpoint),
            &root,
            &context(Some(&statik), None, false),
        );
        assert!(matches!(disposition, PageDisposition::Reuse { .. }));
        // Damaged artifact (hash mismatch) → reprocess.
        std::fs::write(root.join("page-0001.md"), "tampered").unwrap();
        let context = context(Some(&statik), None, false);
        let disposition = classify(&CheckpointFile::V6(v6_native(true)), &root, &context);
        assert!(matches!(disposition, PageDisposition::Reprocess { .. }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn degenerated_pages_never_reuse() {
        let root = PathBuf::from("nowhere");
        let mut checkpoint = v6_native(true);
        checkpoint.degenerated = true;
        let current = identity();
        // The degeneration gate fires before any identity work: even with a
        // matching statik + session the page reprocesses.
        let statik = StaticInferenceIdentity::from_execution(&current);
        assert!(matches!(
            classify(
                &CheckpointFile::V6(checkpoint),
                &root,
                &context(Some(&statik), Some(&current), false)
            ),
            PageDisposition::Reprocess {
                reason: "degenerated page"
            }
        ));
    }

    #[test]
    fn ocr_reuse_without_pending_decode_needs_no_session_rblk8() {
        // Fully-reused document: pre-compare passes, no pending decode →
        // reuse with ZERO prepare/load, even though no session exists.
        let root = std::env::temp_dir().join(format!("ocrx-resume-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0002.md"), "ocr body").unwrap();
        std::fs::write(root.join("page-0002.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = v6_ocr(2);
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&root.join("page-0002.md"), &root).unwrap();
        let current = identity();
        let statik = StaticInferenceIdentity::from_execution(&current);
        let context = context(Some(&statik), None, false);
        let disposition = classify(&CheckpointFile::V6(checkpoint), &root, &context);
        assert!(matches!(disposition, PageDisposition::Reuse { .. }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ocr_with_pending_decode_requires_the_final_compare() {
        let root = std::env::temp_dir().join(format!("ocrx-resume-fin-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0002.md"), "ocr body").unwrap();
        std::fs::write(root.join("page-0002.json"), "{\"schema_version\":1}").unwrap();
        let mut checkpoint = v6_ocr(2);
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&root.join("page-0002.md"), &root).unwrap();
        let current = identity();
        let statik = StaticInferenceIdentity::from_execution(&current);
        // Pending decode but no session yet → reprocess (cannot authorize).
        assert!(matches!(
            classify(
                &CheckpointFile::V6(checkpoint.clone()),
                &root,
                &context(Some(&statik), None, true)
            ),
            PageDisposition::Reprocess { .. }
        ));
        // Matching session identity → reuse.
        assert!(matches!(
            classify(
                &CheckpointFile::V6(checkpoint.clone()),
                &root,
                &context(Some(&statik), Some(&current), true)
            ),
            PageDisposition::Reuse { .. }
        ));
        // Actual execution change (batch depth 16 run) → reprocess (RBLK-6).
        let mut drifted = identity();
        drifted.batch_depth = 16;
        assert!(matches!(
            classify(
                &CheckpointFile::V6(checkpoint.clone()),
                &root,
                &context(Some(&statik), Some(&drifted), true)
            ),
            PageDisposition::Reprocess {
                reason: "final execution identity mismatch"
            }
        ));
        // Display-only change → still reuse (RBLK-7 discriminating test).
        let mut relabeled = identity();
        relabeled.display.quantization = "Q4_K_X".to_owned();
        assert!(matches!(
            classify(
                &CheckpointFile::V6(checkpoint),
                &root,
                &context(Some(&statik), Some(&relabeled), true)
            ),
            PageDisposition::Reuse { .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn v5_ocr_complete_pages_reprocess_and_pending_recovers() {
        let root = PathBuf::from("nowhere");
        assert!(matches!(
            classify(
                &CheckpointFile::V5(v5_ocr_complete(3)),
                &root,
                &context(None, None, true)
            ),
            PageDisposition::Reprocess { .. }
        ));
        assert!(matches!(
            classify(
                &CheckpointFile::V5(v5_pending(4)),
                &root,
                &context(None, None, true)
            ),
            PageDisposition::PendingOcr
        ));
    }

    #[test]
    fn legacy_versions_are_never_reused() {
        let root = PathBuf::from("nowhere");
        assert!(matches!(
            classify(
                &CheckpointFile::LegacyUnsupported { page_hint: Some(1) },
                &root,
                &context(None, None, false)
            ),
            PageDisposition::Reprocess {
                reason: "unsupported checkpoint version"
            }
        ));
    }

    // --- Availability-flip bypass vs pipeline identity (review BLOCK-1,
    // 2026-12-29): a pipeline switch is an output change, not an
    // availability flip, and must reprocess in BOTH directions. The
    // fixture is the P3-2 upgrade path: an old whole-page checkpoint that
    // used the structure engine, non-triggered (`qualified: false`), read
    // under a region-native request.

    /// A Complete OCR checkpoint whose structure arm is `degraded` and whose
    /// table-routing arm is armed (whole-page shape, `page_pipeline: None`).
    fn flip_checkpoint() -> V6Checkpoint {
        let mut checkpoint = v6_ocr(1);
        let ocr = checkpoint
            .compatibility
            .ocr
            .as_mut()
            .expect("v6_ocr carries an OCR identity");
        ocr.table_structure_reread = Some(ocrx_output::StructureRereadIdentity {
            engine: "slanet".to_owned(),
            models_revision: "rev".to_owned(),
            protocol_revision: "proto".to_owned(),
            device: "gpu".to_owned(),
            availability: "degraded".to_owned(),
            degraded_reason: Some("worker died".to_owned()),
            degraded_from_page: None,
            paddleocr: "paddleocr".to_owned(),
            paddlex: "paddlex".to_owned(),
            paddlepaddle: "paddlepaddle".to_owned(),
            models_sha256: std::collections::BTreeMap::new(),
        });
        ocr.table_routing_model_id = "PP-DocLayoutV4_onnx".to_owned();
        ocr.table_routing_assets_sha256 = "assets-sha".to_owned();
        ocr.table_routing_pipeline = "table-route-v1".to_owned();
        checkpoint
    }

    /// Writes the artifacts the integrity gate checks plus the D-71
    /// `qualified: false` trigger proof.
    fn flip_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ocrx-flip-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("page-0001.md"), "body").unwrap();
        std::fs::write(root.join("page-0001.json"), "{\"schema_version\":1}").unwrap();
        std::fs::write(
            root.join("page-0001.trigger.json"),
            "{\"qualified\": false}",
        )
        .unwrap();
        root
    }

    fn classify_flip(
        checkpoint: &V6Checkpoint,
        root: &Path,
        side: &ScanOcrSide,
    ) -> PageDisposition {
        let statik = crate::test_support::statik();
        let mut checkpoint = checkpoint.clone();
        checkpoint.output_sha256 =
            ocrx_output::artifact_sha256(&root.join("page-0001.md"), root).unwrap();
        classify(
            &CheckpointFile::V6(checkpoint),
            root,
            &ResumeContext {
                input_sha256: "hash",
                pdf: &crate::test_support::pdf_identity(),
                side,
                statik: Some(&statik),
                session_identity: None,
                has_pending_decode: false,
            },
        )
    }

    #[test]
    fn a_whole_page_checkpoint_never_rides_the_flip_into_a_region_native_run() {
        let root = flip_root("w2r");
        let mut side = crate::test_support::side();
        side.page_pipeline = Some(ocrx_output::PagePipelineIdentity {
            version: "region-native-v3".to_owned(),
            image_min_tokens: 144,
            image_max_tokens: 1280,
            image_placement: "in_prompt".to_owned(),
            batch_depth: 4,
            layout_model_id: "PP-DocLayoutV4_onnx".to_owned(),
            layout_assets_sha256: "layout-sha".to_owned(),
            layout_merge_blocks: false,
            layout_crop_rule: "official".to_owned(),
            layout_postprocess_sha256: "postprocess-sha".to_owned(),
        });
        // Before the fix this classified as Reuse: the bypass base skipped
        // the page-pipeline and table-routing identities.
        assert!(matches!(
            classify_flip(&flip_checkpoint(), &root, &side),
            PageDisposition::Reprocess { .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_region_native_checkpoint_never_rides_the_flip_into_a_whole_page_run() {
        let root = flip_root("r2w");
        let mut checkpoint = flip_checkpoint();
        let ocr = checkpoint
            .compatibility
            .ocr
            .as_mut()
            .expect("v6_ocr carries an OCR identity");
        ocr.page_pipeline = Some(ocrx_output::PagePipelineIdentity {
            version: "region-native-v3".to_owned(),
            image_min_tokens: 144,
            image_max_tokens: 1280,
            image_placement: "in_prompt".to_owned(),
            batch_depth: 4,
            layout_model_id: "PP-DocLayoutV4_onnx".to_owned(),
            layout_assets_sha256: "layout-sha".to_owned(),
            layout_merge_blocks: false,
            layout_crop_rule: "official".to_owned(),
            layout_postprocess_sha256: "postprocess-sha".to_owned(),
        });
        let mut side = crate::test_support::side();
        side.table_structure_reread = None;
        assert!(matches!(
            classify_flip(&checkpoint, &root, &side),
            PageDisposition::Reprocess { .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_flip_still_reuses_when_every_output_identity_agrees() {
        let root = flip_root("same");
        let mut side = crate::test_support::side();
        side.table_routing_model_id = "PP-DocLayoutV4_onnx".to_owned();
        side.table_routing_assets_sha256 = "assets-sha".to_owned();
        side.table_routing_pipeline = "table-route-v1".to_owned();
        // Same page pipeline (None both sides), same routing identity, only
        // the structure availability flips: the bypass keeps its purpose.
        assert!(matches!(
            classify_flip(&flip_checkpoint(), &root, &side),
            PageDisposition::Reuse { .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_table_routing_change_is_not_an_availability_flip() {
        let root = flip_root("routing");
        let mut side = crate::test_support::side();
        // Different routing pipeline than the checkpoint carries.
        side.table_routing_model_id = "PP-DocLayoutV4_onnx".to_owned();
        side.table_routing_assets_sha256 = "assets-sha".to_owned();
        side.table_routing_pipeline = "table-route-v2".to_owned();
        assert!(matches!(
            classify_flip(&flip_checkpoint(), &root, &side),
            PageDisposition::Reprocess { .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }
}
