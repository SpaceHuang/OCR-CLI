//! Region-native page pipeline (plan `docs/develop/paddleocr-vl-region-native-pipeline-plan-2026-12-26.md`,
//! §3): layout detection → one task per region → assembly.
//!
//! * The module root holds the identity seam (D-8): the behavior version
//!   entering the compatibility record, the identity builder fed from the
//!   adapter's capability profile, and the runtime image budget per page
//!   mode.
//! * [`labels`]: what happens to each layout class (policy as data).
//! * [`manifest`]: the layout manifest's post-processing section (D-2) as
//!   the filter configuration and the label policy.
//! * [`structure`]: the structure stage behind a port — detection and the
//!   official post-processing yield the regions in reading order.
//! * [`plan`]: the kept regions of a page become decode tasks — task tag,
//!   crop (D-11), output cap — and page-local batches (D-4).
//! * [`decode`]: the tasks decode through the session (batched, the frozen
//!   repetition retry) and become blocks; the per-page region audit.
//! * [`assemble`] with [`truncation`]: decoded regions become the page's
//!   markdown (official repetition truncation and delimiter normalization,
//!   the measured per-label shape).
//!
//! The per-page branch itself — the loop that ties the stages together,
//! with the empty-plan fallback to the whole-page path (D-9) — is
//! `crate::window::run_pages_region_native`.

pub mod assemble;
pub mod decode;
pub mod labels;
pub mod manifest;
pub mod merge;
pub mod plan;
pub mod structure;
pub mod truncation;

pub use assemble::assemble_page;
pub use decode::{
    DecodedRegion, PageDecode, RegionDecoder, audit_json, raw_json, region_audit_name,
};
pub use labels::LabelPolicy;
pub use manifest::{label_policy, postprocess_config};
pub use merge::{CollapsedRegions, MergeAlign, MergeMember, merge_regions, stitch};
pub use plan::{PagePlan, RegionTask, batches, plan_page};
pub use structure::{DetectorFactory, DetectorSource, LayoutSource, LayoutSourceFactory};

/// Pipeline behavior version (D-8): bump whenever a region-native page's
/// output can change for the same inputs — a prompt, crop rule, assembly
/// rule, decode retry, or post-processing change. Written into
/// [`ocrx_output::PagePipelineIdentity::version`] only when the effective
/// page mode is region-native.
///
/// * `region-native-v1` — the first real-binary run (G2, commit `85aa741`).
/// * `region-native-v2` — the profile's repetition guard rides every region
///   request: PaddleOCR-VL region crops decode without the frozen early
///   stop, which had cut four legitimately repetitive regions short.
/// * `region-native-v3` — the official crop rule became the default
///   (appendix C.17): every region quad truncates per `_page_region`'s
///   `max(0, int(v))` instead of the simulation's +1 expansion, so each
///   crop shifts by a pixel and v2 checkpoints re-scan (D-12).
pub const PAGE_PIPELINE_VERSION: &str = "region-native-v3";

use ocrx_inference_api::{CapabilityProfile, ImageBudget};
use ocrx_models::layout::LayoutPostProcess;
use ocrx_output::PagePipelineIdentity;

use crate::compatibility::RereadOptions;

/// Builds the page-pipeline identity (D-8) for a region-native run from the
/// adapter's capability profile, the resolved layout model identity
/// (`layout_model_id` + `layout_assets_sha256`; the regions path of
/// [`RereadOptions`] plays no part — region-native detects per page), and
/// the region-plan configuration (appendix C.18): the grouping knob, the
/// crop rule, and the effective post-processing configuration, whose
/// canonical encoding is digested so a changed config re-scans on resume.
///
/// # Errors
///
/// [`ocrx_inference_api::InferenceError::UnsupportedCapability`] when the
/// profile cannot run region-native: no region tasks, an image budget it
/// does not declare, or region prompts mixing image placements.
pub fn page_pipeline_identity(
    profile: &CapabilityProfile,
    layout: &RereadOptions,
    merge_blocks: bool,
    official_crop: bool,
    postprocess: &LayoutPostProcess,
) -> Result<PagePipelineIdentity, ocrx_inference_api::InferenceError> {
    let image_budget = profile.image_budget.ok_or_else(|| {
        ocrx_inference_api::InferenceError::UnsupportedCapability(
            "region-native pipeline needs an adapter-declared image budget".to_owned(),
        )
    })?;
    let placement = profile.image_placement().ok_or_else(|| {
        ocrx_inference_api::InferenceError::UnsupportedCapability(
            "region-native pipeline needs region tasks with one image placement".to_owned(),
        )
    })?;
    Ok(PagePipelineIdentity {
        version: PAGE_PIPELINE_VERSION.to_owned(),
        image_min_tokens: image_budget.min_tokens(),
        image_max_tokens: image_budget.max_tokens(),
        image_placement: placement.as_str().to_owned(),
        batch_depth: profile.region_batch_depth,
        layout_model_id: layout.layout_model_id.clone(),
        layout_assets_sha256: layout.layout_assets_sha256.clone(),
        layout_merge_blocks: merge_blocks,
        layout_crop_rule: if official_crop { "official" } else { "d11" }.to_owned(),
        layout_postprocess_sha256: postprocess_digest(postprocess),
    })
}

/// sha256 over the post-processing configuration's canonical serde_json
/// encoding — struct field order is serde's, so the digest is deterministic.
#[must_use]
fn postprocess_digest(postprocess: &LayoutPostProcess) -> String {
    let canonical = serde_json::to_vec(postprocess).expect("LayoutPostProcess serializes");
    ocrx_output::sha256(&canonical)
}

/// The image token budget the runtime loads with: the adapter's declared
/// budget on the region-native path, the scan-level fixed budget otherwise
/// (whole-page products stay byte-identical — P0-4/G1: on the pinned runtime
/// both load the same projector limits for PaddleOCR-VL).
#[must_use]
pub fn runtime_image_budget(
    profile: &CapabilityProfile,
    region_native: bool,
    scan_max_image_tokens: u32,
) -> ImageBudget {
    if region_native {
        profile
            .image_budget
            .unwrap_or(ImageBudget::Fixed(scan_max_image_tokens))
    } else {
        ImageBudget::Fixed(scan_max_image_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::{PageMode, RegionKind, RegionTaskSpec};

    fn profile(budget: Option<ImageBudget>) -> CapabilityProfile {
        CapabilityProfile {
            page_mode: PageMode::RegionNative,
            region_tasks: vec![RegionTaskSpec {
                kind: RegionKind::Text,
                prompt: "<|begin_of_sentence|>User: <__media__>OCR:\nAssistant:\n".to_owned(),
                max_output_tokens: 64,
            }],
            image_budget: budget,
            region_batch_depth: 4,
            ..CapabilityProfile::default()
        }
    }

    fn layout() -> RereadOptions {
        RereadOptions {
            layout_model_id: "PP-DocLayoutV4_onnx".to_owned(),
            layout_assets_sha256: "abc".to_owned(),
            regions_path: std::path::PathBuf::new(),
        }
    }

    #[test]
    fn identity_carries_every_region_decode_input() {
        let identity = page_pipeline_identity(
            &profile(Some(ImageBudget::Range {
                min_tokens: 144,
                max_tokens: 1280,
            })),
            &layout(),
            false,
            true,
            &LayoutPostProcess::default(),
        )
        .unwrap();
        assert_eq!(identity.version, PAGE_PIPELINE_VERSION);
        assert_eq!(identity.image_min_tokens, 144);
        assert_eq!(identity.image_max_tokens, 1280);
        assert_eq!(identity.image_placement, "in_prompt");
        assert_eq!(identity.batch_depth, 4);
        assert_eq!(identity.layout_model_id, "PP-DocLayoutV4_onnx");
        assert_eq!(identity.layout_assets_sha256, "abc");
        // The region-plan configuration rides the identity (C.18): the
        // grouping knob, the crop rule spelling, and the post-processing
        // digest of the exact effective configuration.
        assert!(!identity.layout_merge_blocks);
        assert_eq!(identity.layout_crop_rule, "official");
        assert_eq!(
            identity.layout_postprocess_sha256,
            postprocess_digest(&LayoutPostProcess::default())
        );
        let d11 = page_pipeline_identity(
            &profile(Some(ImageBudget::Range {
                min_tokens: 144,
                max_tokens: 1280,
            })),
            &layout(),
            true,
            false,
            &LayoutPostProcess::default(),
        )
        .unwrap();
        assert!(d11.layout_merge_blocks);
        assert_eq!(d11.layout_crop_rule, "d11");
        assert_ne!(identity, d11);
    }

    #[test]
    fn an_incomplete_profile_yields_no_identity() {
        assert!(matches!(
            page_pipeline_identity(
                &profile(None),
                &layout(),
                false,
                true,
                &LayoutPostProcess::default()
            ),
            Err(ocrx_inference_api::InferenceError::UnsupportedCapability(_))
        ));
        assert!(matches!(
            page_pipeline_identity(
                &CapabilityProfile::default(),
                &layout(),
                false,
                true,
                &LayoutPostProcess::default()
            ),
            Err(ocrx_inference_api::InferenceError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn the_runtime_budget_follows_the_page_mode() {
        let range = ImageBudget::Range {
            min_tokens: 144,
            max_tokens: 1280,
        };
        let declared = profile(Some(range));
        assert_eq!(runtime_image_budget(&declared, true, 1024), range);
        assert_eq!(
            runtime_image_budget(&declared, false, 1024),
            ImageBudget::Fixed(1024)
        );
        // No declared budget: the scan-level number on either path.
        assert_eq!(
            runtime_image_budget(&profile(None), true, 2048),
            ImageBudget::Fixed(2048)
        );
    }
}
