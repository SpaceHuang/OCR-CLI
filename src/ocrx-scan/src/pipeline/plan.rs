//! Page planning: the kept layout regions of one page, in reading order,
//! become the list of decode tasks for that page — which task tag, which
//! crop (official truncation by default), which output cap — and the
//! page-local batches the tasks are submitted in (plan D-4).

use ocrx_inference_api::{CapabilityProfile, RegionKind};
use ocrx_layout::postprocess::{Region, crop_rect, crop_rect_official};

use super::labels::{Disposition, LabelPolicy};

/// The region crop rule: the official truncation (`_page_region`'s
/// `max(0, int(v))` — the shipped default since the C.17 switch) or the
/// simulation's +1 expansion (plan D-11), restored by the
/// `OCRX_LAYOUT_CROP_RULE=d11` experiment seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CropRule {
    #[default]
    Official,
    D11,
}

impl CropRule {
    /// The pixel crop of one region's quad under this rule.
    #[must_use]
    pub fn crop(&self, quad: &ocrx_layout::Quad, w: u32, h: u32) -> Option<[u32; 4]> {
        match self {
            Self::D11 => crop_rect(quad, w, h),
            Self::Official => crop_rect_official(quad, w, h),
        }
    }
}

/// One region to decode.
#[derive(Debug, Clone, PartialEq)]
pub struct RegionTask {
    /// Index into the region list handed to [`plan_page`].
    pub region: usize,
    pub class_id: usize,
    pub kind: RegionKind,
    /// Markdown heading level (`1` document title, `2` paragraph title).
    pub title_level: Option<u8>,
    /// Crop rectangle in page pixels: `[left, top, right, bottom]`, the
    /// official truncation rule (`max(0, int(v))` per edge); the D-11 +1
    /// expansion (one extra pixel on the right and bottom) is the
    /// experiment arm.
    pub crop: [u32; 4],
    /// The adapter's prompt for the kind, bytes verbatim.
    pub prompt: String,
    pub max_output_tokens: u32,
    /// Phase 4 (D-6, appendix C.14): when this task merges adjacent text
    /// regions, the member crops and their per-step alignments — the
    /// decoder stitches them into one request image. Empty = a single
    /// region decodes alone.
    pub merged: Vec<crate::pipeline::merge::MergeMember>,
}

/// A kept region the pipeline does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRegion {
    pub region: usize,
    pub class_id: usize,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The label policy ignores the class or treats it as an image.
    NotDecoded,
    /// The crop would be smaller than 2×2 pixels.
    CropTooSmall,
}

/// The decode plan of one page.
#[derive(Debug, Clone, PartialEq)]
pub struct PagePlan {
    /// Tasks in reading order (plan D-4: batch composition is a pure
    /// function of this list).
    pub tasks: Vec<RegionTask>,
    pub skipped: Vec<SkippedRegion>,
}

impl PagePlan {
    /// True when nothing is to decode — the caller's cue for the empty-page
    /// protection (plan D-9).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

/// Plans one page: every kept region gets its disposition from the label
/// policy and, when decoded, its task from the adapter's capability. A kind
/// the adapter has no task for falls back to its text task; a region whose
/// kind has neither is skipped.
#[must_use]
pub fn plan_page(
    regions: &[Region],
    members: &[Vec<crate::pipeline::merge::MergeMember>],
    profile: &CapabilityProfile,
    policy: &LabelPolicy,
    page_width: u32,
    page_height: u32,
    crop_rule: CropRule,
) -> PagePlan {
    let task_for = |kind: RegionKind| {
        profile
            .region_task(kind)
            .or_else(|| profile.region_task(RegionKind::Text))
    };
    let mut tasks = Vec::new();
    let mut skipped = Vec::new();
    for (index, region) in regions.iter().enumerate() {
        let kind = match policy.disposition(region.class_id) {
            Disposition::Ignored | Disposition::Image => {
                skipped.push(SkippedRegion {
                    region: index,
                    class_id: region.class_id,
                    reason: SkipReason::NotDecoded,
                });
                continue;
            }
            Disposition::Decode(kind) => kind,
        };
        let Some(spec) = task_for(kind) else {
            skipped.push(SkippedRegion {
                region: index,
                class_id: region.class_id,
                reason: SkipReason::NotDecoded,
            });
            continue;
        };
        let Some(crop) = crop_rule.crop(&region.quad, page_width, page_height) else {
            skipped.push(SkippedRegion {
                region: index,
                class_id: region.class_id,
                reason: SkipReason::CropTooSmall,
            });
            continue;
        };
        tasks.push(RegionTask {
            region: index,
            class_id: region.class_id,
            kind: spec.kind,
            title_level: policy.title_level(region.class_id),
            crop,
            prompt: spec.prompt.clone(),
            max_output_tokens: spec.max_output_tokens,
            merged: members.get(index).cloned().unwrap_or_default(),
        });
    }
    PagePlan { tasks, skipped }
}

/// Splits the tasks into page-local batches of at most `depth` consecutive
/// tasks (plan D-4): the tail batch is shorter, batches never cross a page
/// boundary, so resuming from a page boundary reproduces the composition.
/// A `depth` below 1 decodes one task per batch.
#[must_use]
pub fn batches(tasks: &[RegionTask], depth: u32) -> Vec<&[RegionTask]> {
    let depth = usize::try_from(depth.max(1)).unwrap_or(usize::MAX);
    tasks.chunks(depth).collect()
}

/// The batches of [`batches`] as index ranges into the task list — for a
/// consumer that keys its per-task state by position.
#[must_use]
pub fn batch_ranges(task_count: usize, depth: u32) -> Vec<std::ops::Range<usize>> {
    let depth = usize::try_from(depth.max(1)).unwrap_or(usize::MAX);
    (0..task_count)
        .step_by(depth)
        .map(|start| start..start.saturating_add(depth).min(task_count))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::{PageMode, RegionTaskSpec};

    fn quad(x: f64, y: f64, w: f64, h: f64) -> [[f64; 2]; 4] {
        [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
    }

    fn region(class_id: usize, quad: [[f64; 2]; 4]) -> Region {
        Region {
            candidate: 0,
            class_id,
            score: 0.9,
            quad,
            rank: 0,
        }
    }

    fn spec(kind: RegionKind, tag: &str, max_output_tokens: u32) -> RegionTaskSpec {
        RegionTaskSpec {
            kind,
            prompt: format!("<|begin_of_sentence|>User: <__media__>{tag}\nAssistant:\n"),
            max_output_tokens,
        }
    }

    fn profile() -> CapabilityProfile {
        CapabilityProfile {
            page_mode: PageMode::RegionNative,
            region_tasks: vec![
                spec(RegionKind::Text, "OCR:", 4096),
                spec(RegionKind::Title, "OCR:", 4096),
                spec(RegionKind::Table, "Table Recognition:", 8192),
                spec(RegionKind::Formula, "Formula Recognition:", 4096),
            ],
            region_batch_depth: 4,
            ..CapabilityProfile::default()
        }
    }

    #[test]
    fn every_disposition_maps_to_its_task_crop_and_title_level() {
        let regions = vec![
            region(22, quad(10.2, 20.7, 99.6, 49.2)),
            region(21, quad(0.0, 100.0, 500.0, 300.0)),
            region(5, quad(0.0, 500.0, 200.0, 50.0)),
            region(6, quad(0.0, 0.0, 400.0, 40.0)),
            region(17, quad(0.0, 60.0, 300.0, 30.0)),
            region(16, quad(0.0, 900.0, 50.0, 20.0)),
            region(14, quad(0.0, 0.0, 1000.0, 1200.0)),
        ];
        let plan = plan_page(
            &regions,
            &[],
            &profile(),
            &LabelPolicy::default(),
            1000,
            1200,
            CropRule::default(),
        );
        let kinds: Vec<(usize, RegionKind, Option<u8>)> = plan
            .tasks
            .iter()
            .map(|t| (t.class_id, t.kind, t.title_level))
            .collect();
        assert_eq!(
            kinds,
            [
                (22, RegionKind::Text, None),
                (21, RegionKind::Table, None),
                (5, RegionKind::Formula, None),
                (6, RegionKind::Text, Some(1)),
                (17, RegionKind::Text, Some(2)),
            ]
        );
        // Official truncation (the default): `max(0, int(v))` per edge.
        assert_eq!(plan.tasks[0].crop, [10, 20, 109, 69]);
        assert_eq!(plan.tasks[1].crop, [0, 100, 500, 400]);
        // The D-11 experiment arm keeps the +1 expansion on the right/bottom.
        let d11 = plan_page(
            &regions,
            &[],
            &profile(),
            &LabelPolicy::default(),
            1000,
            1200,
            CropRule::D11,
        );
        assert_eq!(d11.tasks[0].crop, [10, 20, 111, 71]);
        assert_eq!(d11.tasks[1].crop, [0, 100, 501, 401]);
        // The adapter's prompt bytes and output cap per kind.
        assert!(plan.tasks[1].prompt.contains("Table Recognition:"));
        assert_eq!(plan.tasks[1].max_output_tokens, 8192);
        assert!(plan.tasks[2].prompt.contains("Formula Recognition:"));
        assert_eq!(plan.tasks[2].max_output_tokens, 4096);
        assert!(plan.tasks[0].prompt.contains("OCR:"));
        // Ignored and image classes are not decoded.
        assert_eq!(
            plan.skipped,
            vec![
                SkippedRegion {
                    region: 5,
                    class_id: 16,
                    reason: SkipReason::NotDecoded
                },
                SkippedRegion {
                    region: 6,
                    class_id: 14,
                    reason: SkipReason::NotDecoded
                },
            ]
        );
        assert!(!plan.is_empty());
    }

    #[test]
    fn a_kind_without_a_task_falls_back_to_text_then_skips() {
        // Text-only adapter: formula and table regions decode as text.
        let text_only = CapabilityProfile {
            region_tasks: vec![spec(RegionKind::Text, "OCR:", 4096)],
            ..CapabilityProfile::default()
        };
        let regions = vec![
            region(21, quad(0.0, 0.0, 50.0, 50.0)),
            region(5, quad(0.0, 100.0, 50.0, 50.0)),
        ];
        let plan = plan_page(
            &regions,
            &[],
            &text_only,
            &LabelPolicy::default(),
            500,
            500,
            CropRule::default(),
        );
        assert_eq!(
            plan.tasks.iter().map(|t| t.kind).collect::<Vec<_>>(),
            [RegionKind::Text, RegionKind::Text]
        );
        // No tasks at all: everything is skipped and the plan is empty.
        let plan = plan_page(
            &regions,
            &[],
            &CapabilityProfile::default(),
            &LabelPolicy::default(),
            500,
            500,
            CropRule::default(),
        );
        assert!(plan.is_empty());
        assert_eq!(plan.skipped.len(), 2);
    }

    #[test]
    fn degenerate_crops_are_skipped() {
        let regions = vec![
            region(22, quad(10.0, 10.0, 0.0, 0.0)),
            region(22, quad(10.0, 10.0, 5.0, 5.0)),
        ];
        let plan = plan_page(
            &regions,
            &[],
            &profile(),
            &LabelPolicy::default(),
            100,
            100,
            CropRule::default(),
        );
        assert_eq!(plan.tasks.len(), 1);
        assert_eq!(plan.skipped[0].reason, SkipReason::CropTooSmall);
    }

    #[test]
    fn batches_are_page_local_chunks_of_the_depth() {
        let regions: Vec<Region> = (0..9)
            .map(|i| region(22, quad(10.0 * f64::from(i), 10.0, 50.0, 50.0)))
            .collect();
        let plan = plan_page(
            &regions,
            &[],
            &profile(),
            &LabelPolicy::default(),
            1000,
            100,
            CropRule::default(),
        );
        assert_eq!(plan.tasks.len(), 9);
        let sizes: Vec<usize> = batches(&plan.tasks, 4).iter().map(|b| b.len()).collect();
        assert_eq!(sizes, [4, 4, 1]);
        assert_eq!(batches(&plan.tasks, 1).len(), 9);
        assert_eq!(batches(&plan.tasks, 0).len(), 9, "depth below 1 is serial");
        assert_eq!(batches(&plan.tasks, 100).len(), 1);
        assert!(batches(&[], 4).is_empty());
        // Order is preserved inside every batch.
        for batch in batches(&plan.tasks, 4) {
            assert!(batch.windows(2).all(|w| w[0].region < w[1].region));
        }
        // The index ranges are the same batches.
        for depth in [0, 1, 2, 4, 100] {
            let chunks = batches(&plan.tasks, depth);
            let ranges = batch_ranges(plan.tasks.len(), depth);
            assert_eq!(chunks.len(), ranges.len(), "depth {depth}");
            for (chunk, range) in chunks.iter().zip(&ranges) {
                assert_eq!(*chunk, &plan.tasks[range.clone()], "depth {depth}");
            }
        }
        assert!(batch_ranges(0, 4).is_empty());
        assert_eq!(batch_ranges(9, 4), [0..4, 4..8, 8..9]);
        assert_eq!(batch_ranges(3, u32::MAX), vec![0..3]);
    }
}
