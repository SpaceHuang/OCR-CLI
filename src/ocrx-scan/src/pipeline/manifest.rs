//! The layout manifest's post-processing section (plan D-2) as the two
//! configurations the pipeline runs with: the layout crate's filter
//! configuration and the label policy.

use ocrx_layout::postprocess::PostProcessConfig;
use ocrx_models::layout::LayoutPostProcess;

use super::labels::LabelPolicy;

/// The manifest section as the filter configuration of
/// `ocrx_layout::postprocess`.
#[must_use]
pub fn postprocess_config(manifest: &LayoutPostProcess) -> PostProcessConfig {
    PostProcessConfig {
        threshold: manifest.threshold as f32,
        nms_iou_same: manifest.nms_iou_same,
        nms_iou_diff: manifest.nms_iou_diff,
        image_class_id: manifest.page_image_class_id,
        page_image_portrait: manifest.page_image_portrait,
        page_image_landscape: manifest.page_image_landscape,
        large_class_ids: manifest.large_class_ids.clone(),
        large_covered: manifest.large_covered,
        filter_drop_class_id: manifest.filter_drop_class_id,
        filter_min_side: manifest.filter_min_side,
        filter_inline_class_id: manifest.filter_inline_class_id,
        filter_inline_overlap: manifest.filter_inline_overlap,
        filter_overlap: manifest.filter_overlap,
        filter_exempt_class_ids: manifest.filter_exempt_class_ids.clone(),
        filter_exempt_with: manifest.filter_exempt_with,
    }
}

/// The manifest section as the label policy of the page planner and the
/// assembler.
#[must_use]
pub fn label_policy(manifest: &LayoutPostProcess) -> LabelPolicy {
    LabelPolicy {
        ignored_class_ids: manifest.ignored_class_ids.clone(),
        image_class_ids: manifest.undecoded_class_ids.clone(),
        table_class_ids: manifest.table_class_ids.clone(),
        formula_class_ids: manifest.formula_class_ids.clone(),
        doc_title_class_id: manifest.doc_title_class_id,
        paragraph_title_class_id: manifest.paragraph_title_class_id,
        formula_number_class_id: manifest.formula_number_class_id,
        content_class_id: manifest.content_class_id,
        collapsed_class_ids: manifest.collapsed_class_ids.clone(),
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn the_official_defaults_agree_across_manifest_layout_and_pipeline() {
        let manifest = LayoutPostProcess::default();
        assert_eq!(postprocess_config(&manifest), PostProcessConfig::default());
        assert_eq!(label_policy(&manifest), LabelPolicy::default());
    }

    #[test]
    fn every_section_field_reaches_its_configuration() {
        let manifest = LayoutPostProcess {
            threshold: 0.25,
            nms_iou_same: 0.55,
            nms_iou_diff: 0.95,
            page_image_portrait: 0.9,
            page_image_landscape: 0.8,
            page_image_class_id: 7,
            large_class_ids: vec![1, 2],
            large_covered: 0.85,
            filter_drop_class_id: 19,
            filter_min_side: 8.0,
            filter_inline_class_id: 16,
            filter_inline_overlap: 0.45,
            filter_overlap: 0.65,
            filter_exempt_class_ids: vec![3, 9],
            filter_exempt_with: 9,
            ignored_class_ids: vec![1],
            undecoded_class_ids: vec![2],
            table_class_ids: vec![22],
            formula_class_ids: vec![4],
            doc_title_class_id: 5,
            paragraph_title_class_id: 8,
            formula_number_class_id: 10,
            content_class_id: 11,
            collapsed_class_ids: vec![12, 13],
        };
        let config = postprocess_config(&manifest);
        assert_eq!(config.threshold, 0.25);
        assert_eq!(config.nms_iou_same, 0.55);
        assert_eq!(config.nms_iou_diff, 0.95);
        assert_eq!(config.image_class_id, 7);
        assert_eq!(config.page_image_portrait, 0.9);
        assert_eq!(config.page_image_landscape, 0.8);
        assert_eq!(config.large_class_ids, [1, 2]);
        assert_eq!(config.large_covered, 0.85);
        assert_eq!(config.filter_drop_class_id, 19);
        assert_eq!(config.filter_min_side, 8.0);
        assert_eq!(config.filter_inline_class_id, 16);
        assert_eq!(config.filter_inline_overlap, 0.45);
        assert_eq!(config.filter_overlap, 0.65);
        assert_eq!(config.filter_exempt_class_ids, [3, 9]);
        assert_eq!(config.filter_exempt_with, 9);
        let policy = label_policy(&manifest);
        assert_eq!(policy.ignored_class_ids, [1]);
        assert_eq!(policy.image_class_ids, [2]);
        assert_eq!(policy.table_class_ids, [22]);
        assert_eq!(policy.formula_class_ids, [4]);
        assert_eq!(
            (
                policy.doc_title_class_id,
                policy.paragraph_title_class_id,
                policy.formula_number_class_id,
                policy.content_class_id
            ),
            (5, 8, 10, 11)
        );
        assert_eq!(policy.collapsed_class_ids, [12, 13]);
    }
}
