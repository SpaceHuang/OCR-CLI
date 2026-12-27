//! What the region-native pipeline does with each layout class: the label
//! policy of the measured configuration. `ocrx-layout` knows the detector
//! and its filters; which regions are decoded, with which task, and how
//! they are titled is the pipeline's business and lives here as data.

use ocrx_inference_api::RegionKind;

/// What happens to a detected region of one layout class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Never decoded, never emitted (`number`, `footnote`, `header`,
    /// `header_image`, `footer`, `footer_image`, `aside_text`).
    Ignored,
    /// Never decoded, no placeholder either (`image`, `header_image`,
    /// `footer_image`, `chart`, `seal`).
    Image,
    /// Decoded with the adapter's task for the kind.
    Decode(RegionKind),
}

/// The per-class policy of one layout model's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelPolicy {
    /// Classes dropped before planning.
    pub ignored_class_ids: Vec<usize>,
    /// Classes kept out of the output without a placeholder.
    pub image_class_ids: Vec<usize>,
    /// Classes decoded with the table task (`table`).
    pub table_class_ids: Vec<usize>,
    /// Classes decoded with the formula task (`display_formula`,
    /// `inline_formula`).
    pub formula_class_ids: Vec<usize>,
    /// The document title (`doc_title`): a level-1 heading.
    pub doc_title_class_id: usize,
    /// The paragraph title (`paragraph_title`): a level-2 heading.
    pub paragraph_title_class_id: usize,
    /// The formula number (`formula_number`): loses its dollars when its
    /// delimiters are normalized.
    pub formula_number_class_id: usize,
    /// The class whose line breaks are kept, each followed by a space
    /// (`content`).
    pub content_class_id: usize,
    /// The classes whose soft line breaks collapse (`vertical_text`,
    /// `vision_footnote`).
    pub collapsed_class_ids: Vec<usize>,
}

impl Default for LabelPolicy {
    fn default() -> Self {
        Self {
            ignored_class_ids: vec![16, 10, 12, 13, 8, 9, 2],
            image_class_ids: vec![14, 13, 9, 3, 20],
            table_class_ids: vec![21],
            formula_class_ids: vec![5, 15],
            doc_title_class_id: 6,
            paragraph_title_class_id: 17,
            formula_number_class_id: 11,
            content_class_id: 4,
            collapsed_class_ids: vec![23, 24],
        }
    }
}

impl LabelPolicy {
    /// The disposition of one layout class.
    #[must_use]
    pub fn disposition(&self, class_id: usize) -> Disposition {
        if self.ignored_class_ids.contains(&class_id) {
            Disposition::Ignored
        } else if self.image_class_ids.contains(&class_id) {
            Disposition::Image
        } else if self.table_class_ids.contains(&class_id) {
            Disposition::Decode(RegionKind::Table)
        } else if self.formula_class_ids.contains(&class_id) {
            Disposition::Decode(RegionKind::Formula)
        } else {
            Disposition::Decode(RegionKind::Text)
        }
    }

    /// The markdown heading level a decoded class renders with (`1` for
    /// `doc_title`, `2` for `paragraph_title`, none for everything else).
    #[must_use]
    pub fn title_level(&self, class_id: usize) -> Option<u8> {
        if class_id == self.doc_title_class_id {
            Some(1)
        } else if class_id == self.paragraph_title_class_id {
            Some(2)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_matches_the_measured_class_mapping() {
        let policy = LabelPolicy::default();
        assert_eq!(policy.disposition(16), Disposition::Ignored);
        assert_eq!(policy.disposition(2), Disposition::Ignored);
        assert_eq!(policy.disposition(14), Disposition::Image);
        assert_eq!(policy.disposition(20), Disposition::Image);
        assert_eq!(
            policy.disposition(21),
            Disposition::Decode(RegionKind::Table)
        );
        assert_eq!(
            policy.disposition(5),
            Disposition::Decode(RegionKind::Formula)
        );
        assert_eq!(
            policy.disposition(15),
            Disposition::Decode(RegionKind::Formula)
        );
        assert_eq!(
            policy.disposition(22),
            Disposition::Decode(RegionKind::Text)
        );
        assert_eq!(policy.disposition(0), Disposition::Decode(RegionKind::Text));
        assert_eq!(policy.title_level(6), Some(1));
        assert_eq!(policy.title_level(17), Some(2));
        assert_eq!(policy.title_level(22), None);
        assert_eq!(policy.title_level(5), None);
        assert_eq!(
            (
                policy.formula_number_class_id,
                policy.content_class_id,
                policy.collapsed_class_ids.clone()
            ),
            (11, 4, vec![23, 24])
        );
    }
}
