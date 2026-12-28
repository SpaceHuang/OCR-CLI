//! PaddleOCR-VL capability profile (region-native pipeline plan §3.3, D-3,
//! D-7): the tasks the model was trained for, as data the scan branches on.
//!
//! Every region task uses the model's chat template
//! ([`chat_template_prompt`], image inside the prompt). The tags are the
//! upstream task labels; the table task emits OTSL cell tokens, which the
//! scan converts to HTML. The profile's default page mode stays whole-page
//! until the region-native gate passes (D-1) — flipping it is the one-line
//! default change of P3-2.

use ocrx_inference_api::{
    CapabilityProfile, PageMode, RegionKind, RegionTaskSpec, RepetitionGuard, TableWireFormat,
};

use crate::adapter::{IMAGE_BUDGET, chat_template_prompt};

/// D-1: the default the `--page-pipeline auto` request resolves to. P3-2
/// flipped it to [`PageMode::RegionNative`] (2026-12-29: G3 passed under the
/// sample accounting, Overall 95.75 full-set against the 93.72 baseline).
/// The CLI downgrades `auto` to the whole-page pipeline when the executing
/// backend is CPU (G5: region-native costs ~28× per region there); an
/// explicit `--page-pipeline` request always wins.
pub const DEFAULT_PAGE_MODE: PageMode = PageMode::RegionNative;

/// Upstream task tags (PaddleX `PaddleOCRVLLayoutBlockRecognizer`).
pub const TEXT_TAG: &str = "OCR:";
pub const TABLE_TAG: &str = "Table Recognition:";
pub const FORMULA_TAG: &str = "Formula Recognition:";

/// Output caps per region kind (plan D-7). Greedy decode stops at EOS, so a
/// higher cap only lifts truncation; tables get the headroom because they
/// are the only kind the simulation ever saw truncated at 4096.
pub const TEXT_MAX_OUTPUT_TOKENS: u32 = 4096;
pub const TABLE_MAX_OUTPUT_TOKENS: u32 = 8192;
pub const FORMULA_MAX_OUTPUT_TOKENS: u32 = 4096;

/// Region tasks per `submit_window` batch (plan D-4: page-local batches,
/// initial depth 4; G6 freezes 1 or 4).
pub const REGION_BATCH_DEPTH: u32 = 4;

/// The region decode runs without the runtime's frozen repetition early
/// stop. Region crops legitimately repeat tokens the detector reads as a
/// loop — a display formula's `\qquad`, a table cell that recurs row after
/// row — and the first G2 run cut four such regions short (one display
/// formula cost 5.5 of the subset's 7 formula points). A real loop now ends
/// at the task's output cap and loses its repetitive tail to the official
/// truncation in assembly, as in the upstream pipeline.
pub const REGION_REPETITION_GUARD: RepetitionGuard = RepetitionGuard::Truncate;

fn spec(kind: RegionKind, tag: &str, max_output_tokens: u32) -> RegionTaskSpec {
    RegionTaskSpec {
        kind,
        prompt: chat_template_prompt(tag),
        max_output_tokens,
    }
}

/// The capability profile [`crate::adapter::PaddleVLProtocolAdapter`]
/// declares.
#[must_use]
pub fn capability() -> CapabilityProfile {
    CapabilityProfile {
        page_mode: DEFAULT_PAGE_MODE,
        region_tasks: vec![
            spec(RegionKind::Text, TEXT_TAG, TEXT_MAX_OUTPUT_TOKENS),
            spec(RegionKind::Title, TEXT_TAG, TEXT_MAX_OUTPUT_TOKENS),
            spec(RegionKind::Table, TABLE_TAG, TABLE_MAX_OUTPUT_TOKENS),
            spec(RegionKind::Formula, FORMULA_TAG, FORMULA_MAX_OUTPUT_TOKENS),
        ],
        table_wire_format: TableWireFormat::Otsl,
        image_budget: Some(IMAGE_BUDGET),
        region_batch_depth: REGION_BATCH_DEPTH,
        region_repetition_guard: REGION_REPETITION_GUARD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::{
        AdapterId, IMAGE_MARKER, ImagePlacement, PagePipelineSelector, ProtocolAdapter,
    };

    fn adapter_id() -> AdapterId {
        AdapterId::new(crate::ADAPTER_ID).unwrap()
    }

    #[test]
    fn profile_declares_the_three_upstream_tasks_with_template_prompts() {
        let profile = capability();
        assert_eq!(
            profile.page_mode,
            PageMode::RegionNative,
            "P3-2: the default flips after the G3 gate; the CLI keeps CPU on whole-page"
        );
        assert_eq!(profile.table_wire_format, TableWireFormat::Otsl);
        assert_eq!(profile.image_budget, Some(IMAGE_BUDGET));
        assert_eq!(profile.region_batch_depth, 4);
        assert_eq!(
            profile.region_repetition_guard,
            RepetitionGuard::Truncate,
            "the frozen early stop cuts legitimate region output short"
        );
        assert_eq!(profile.region_tasks.len(), 4);
        for (kind, tag, cap) in [
            (RegionKind::Text, TEXT_TAG, TEXT_MAX_OUTPUT_TOKENS),
            (RegionKind::Title, TEXT_TAG, TEXT_MAX_OUTPUT_TOKENS),
            (RegionKind::Table, TABLE_TAG, TABLE_MAX_OUTPUT_TOKENS),
            (RegionKind::Formula, FORMULA_TAG, FORMULA_MAX_OUTPUT_TOKENS),
        ] {
            let task = profile.region_task(kind).expect("kind is declared");
            assert_eq!(task.prompt, chat_template_prompt(tag));
            assert_eq!(task.max_output_tokens, cap);
            assert_eq!(task.prompt.matches(IMAGE_MARKER).count(), 1);
        }
        // The template puts the image inside the prompt (D-3).
        assert_eq!(profile.image_placement(), Some(ImagePlacement::InPrompt));
        assert!(profile.supports_region_native());
    }

    #[test]
    fn selectors_resolve_against_the_declared_default() {
        let profile = capability();
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::Auto, &adapter_id()),
            Ok(PageMode::RegionNative)
        );
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::RegionNative, &adapter_id()),
            Ok(PageMode::RegionNative)
        );
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::WholePage, &adapter_id()),
            Ok(PageMode::WholePage)
        );
    }

    #[test]
    fn the_adapter_returns_the_same_profile() {
        assert_eq!(
            crate::adapter::PaddleVLProtocolAdapter::new().capability(),
            capability()
        );
    }
}
