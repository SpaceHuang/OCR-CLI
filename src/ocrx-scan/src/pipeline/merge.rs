//! Port of PaddleX's `merge_blocks` and its helpers
//! (`calculate_projection_overlap_ratio`, `calculate_overlap_ratio`,
//! `calc_merged_wh`, `merge_images`), translated from
//! `paddlex/inference/pipelines/paddleocr_vl/utils.py` and `lp_utils.py`
//! at commit `2528f22` of <https://github.com/PaddlePaddle/PaddleX>.
//!
//! The official pipeline merges consecutive TEXT regions whose boxes
//! satisfy the cross-column (`is_cross`) or stacked-paragraph
//! (`is_updown_align`) conditions, and the merged group decodes as ONE
//! vertically-stitched crop on a white canvas (per-step
//! `left`/`center`/`right` alignment). Titles and formulas never merge
//! (both merge conditions require the previous AND the candidate block to
//! be text). Images and tables never merge and veto candidate steps their
//! box overlaps. The merged aspect guard (`sum(heights)/max(widths) >= 3`)
//! dissolves a group back into singletons.
//!
//! One deliberate deviation, recorded for the review: when a dissolved
//! (aspect >= 3) group spans non-merge blocks, the official assembly
//! drops them (`idx` jumps past the range without re-inserting); this
//! port re-inserts them — silently dropping a table or image region is
//! never acceptable.
//!
//! Copyright (c) 2024 PaddlePaddle Authors. All Rights Reserved.
//!
//! Licensed under the Apache License, Version 2.0 (the "License");
//! you may not use this file except in compliance with the License.
//! You may obtain a copy of the License at
//!
//! <http://www.apache.org/licenses/LICENSE-2.0>
//!
//! Unless required by applicable law or agreed to in writing, software
//! distributed under the License is distributed on an "AS IS" BASIS,
//! WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//! See the License for the specific language governing permissions and
//! limitations under the License.

use ocrx_layout::postprocess::{Region, crop_rect};

/// `[x_min, y_min, x_max, y_max]` in page pixels (the detection quads are
/// axis-aligned after the official post-processing; the crop rule
/// quantizes to whole pixels).
type Bbox = [f64; 4];

/// Line-overlap ratio: the extent two boxes share on one projection axis
/// divided by the span of their union on that axis; `0` without overlap.
fn projection_overlap_ratio(bbox1: &Bbox, bbox2: &Bbox, horizontal: bool) -> f64 {
    let (start, end) = if horizontal { (0, 2) } else { (1, 3) };
    let intersection_start = bbox1[start].max(bbox2[start]);
    let intersection_end = bbox1[end].min(bbox2[end]);
    let overlap = intersection_end - intersection_start;
    if overlap <= 0.0 {
        return 0.0;
    }
    let reference = bbox1[end].max(bbox2[end]) - bbox1[start].min(bbox2[start]);
    if reference <= 0.0 {
        return 0.0;
    }
    overlap / reference
}

/// Area-overlap ratio: the intersection area divided by the smaller box's
/// area; `0` without overlap or for a degenerate reference.
fn overlap_ratio_small(bbox1: &Bbox, bbox2: &Bbox) -> f64 {
    let inter_width = (bbox1[2].min(bbox2[2]) - bbox1[0].max(bbox2[0])).max(0.0);
    let inter_height = (bbox1[3].min(bbox2[3]) - bbox1[1].max(bbox2[1])).max(0.0);
    if inter_width <= 0.0 || inter_height <= 0.0 {
        return 0.0;
    }
    let reference = ((bbox1[2] - bbox1[0]) * (bbox1[3] - bbox1[1]))
        .min((bbox2[2] - bbox2[0]) * (bbox2[3] - bbox2[1]));
    if reference <= 0.0 {
        return 0.0;
    }
    inter_width * inter_height / reference
}

/// How one merged step aligns the member crops on the shared canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAlign {
    Left,
    Center,
    Right,
}

/// The alignment a stacked merge records: the XOR of the left/right edge
/// alignments (within the official ±5 px tolerance) decides the mode.
fn stacked_alignment(block: &Bbox, prev: &Bbox) -> Option<MergeAlign> {
    let is_aligned = |a: f64, b: f64| (a - b).abs() <= 5.0;
    let left = is_aligned(block[0], prev[0]);
    let right = is_aligned(block[2], prev[2]);
    if left && !right {
        Some(MergeAlign::Left)
    } else if right && !left {
        Some(MergeAlign::Right)
    } else {
        None
    }
}

/// One member of a merged group: its page-pixel crop rectangle and the
/// alignment its step recorded on the stitched canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeMember {
    pub crop: [u32; 4],
    pub align: MergeAlign,
}

/// The region list after the official merge. Merged groups collapse into
/// their head region; `members[i]` lists every folded member's crop and
/// step alignment (empty when region `i` decodes alone).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CollapsedRegions {
    pub regions: Vec<Region>,
    pub members: Vec<Vec<MergeMember>>,
}

/// Applies the official `merge_blocks` to one page's regions (reading
/// order) and returns the collapsed list.
///
/// * `text_label` — the label string the merge conditions accept (the
///   official `"text"`).
/// * `non_merge_labels` — the label strings that never merge and veto
///   candidate steps their box overlaps (images, tables).
/// * `page` — the rendered page size the crop rule clamps to.
///
/// # Panics
///
/// When the internal group indexes are out of range — they are built over
/// the same `regions` slice in this function, so by construction they
/// never are.
#[must_use]
pub fn merge_regions(
    regions: &[Region],
    text_label: &str,
    non_merge_labels: &[&str],
    page: (u32, u32),
) -> CollapsedRegions {
    let boxes: Vec<Bbox> = regions
        .iter()
        .map(|region| aabb_pixels(region.quad, page))
        .collect();
    let crop_of = |index: usize| -> [u32; 4] {
        crop_rect(&regions[index].quad, page.0, page.1).unwrap_or([0, 0, 0, 0])
    };
    // The official conditions compare the block's LABEL STRING against
    // "text" — resolved through the model's label table here.
    let label_of = |class_id: usize| -> &'static str {
        ocrx_layout::LABELS
            .get(class_id)
            .copied()
            .unwrap_or("unknown")
    };
    let is_text = |class_id: usize| label_of(class_id) == text_label;
    let is_non_merge = |class_id: usize| non_merge_labels.contains(&label_of(class_id));

    // Pass 1: the official walk over mergeable blocks. `prev` is the
    // previous mergeable region (non-merge regions do not break the
    // chain), and both the previous and the candidate must be text for
    // either merge condition. Each step is veto-checked against the
    // non-merge boxes.
    let mut groups: Vec<Vec<(usize, MergeAlign)>> = Vec::new(); // (region index, step align)
    let mut prev_mergeable: Option<usize> = None;
    for (idx, region) in regions.iter().enumerate() {
        if is_non_merge(region.class_id) {
            continue;
        }
        let chained = match prev_mergeable {
            Some(prev) if is_text(region.class_id) && is_text(regions[prev].class_id) => {
                let (prev_bbox, bbox) = (&boxes[prev], &boxes[idx]);
                let iou_h = projection_overlap_ratio(bbox, prev_bbox, true);
                let is_cross = iou_h == 0.0
                    && bbox[0] > prev_bbox[2]
                    && bbox[1] < prev_bbox[3]
                    && bbox[0] - prev_bbox[2]
                        < (prev_bbox[2] - prev_bbox[0]).max(bbox[2] - bbox[0]) * 0.3;
                let is_updown = iou_h > 0.0
                    && bbox[3] >= prev_bbox[1]
                    && (bbox[1] - prev_bbox[3]).abs()
                        < (prev_bbox[3] - prev_bbox[1]).max(bbox[3] - bbox[1]) * 0.5
                    && stacked_alignment(bbox, prev_bbox).is_some();
                let union = union_box(prev_bbox, bbox);
                let vetoed = regions.iter().enumerate().any(|(other, other_region)| {
                    is_non_merge(other_region.class_id)
                        && other != idx
                        && other != prev
                        && overlap_ratio_small(&union, &boxes[other]) > 0.0
                });
                if vetoed {
                    None
                } else if is_cross {
                    Some(MergeAlign::Center)
                } else if is_updown {
                    Some(stacked_alignment(bbox, prev_bbox).unwrap_or(MergeAlign::Center))
                } else {
                    None
                }
            }
            _ => None,
        };
        match (chained, groups.last_mut()) {
            (Some(align), Some(group)) => {
                group.push((idx, align));
            }
            _ => groups.push(vec![(idx, MergeAlign::Left)]),
        }
        prev_mergeable = Some(idx);
    }

    // Pass 2: the aspect guard. A group whose merged canvas is
    // sum(heights)/max(widths) >= 3 dissolves into singletons
    // (`calc_merged_wh` runs on the member crops).
    let canvas = |group: &[(usize, MergeAlign)]| -> (u32, u32) {
        let widths: Vec<u32> = group
            .iter()
            .map(|(index, _)| {
                let crop = crop_of(*index);
                crop[2] - crop[0]
            })
            .collect();
        let heights: Vec<u32> = group
            .iter()
            .map(|(index, _)| {
                let crop = crop_of(*index);
                crop[3] - crop[1]
            })
            .collect();
        (
            widths.iter().max().copied().unwrap_or(0),
            heights.iter().sum(),
        )
    };
    let dissolved: Vec<bool> = groups
        .iter()
        .map(|group| {
            let (w, h) = canvas(group);
            w > 0 && u64::from(h) >= 3 * u64::from(w)
        })
        .collect();

    // Pass 3: the official result order. A group's head emits with its
    // folded members; a dissolved group emits its members as separate
    // regions; non-merge regions inside a group's span re-insert after it
    // (the official drops them there — this port re-inserts, see the
    // module header).
    let mut collapsed = CollapsedRegions::default();
    let mut idx = 0_usize;
    while idx < regions.len() {
        let group_ordinal = groups.iter().position(|group| group[0].0 == idx);
        let mergeable_group = match group_ordinal {
            Some(ordinal) => !dissolved[ordinal] && groups[ordinal].len() > 1,
            None => false,
        };
        if let Some(ordinal) = group_ordinal.filter(|_ordinal| mergeable_group) {
            let group = &groups[ordinal];
            let head = group[0].0;
            let mut members: Vec<MergeMember> = group
                .iter()
                .map(|(index, align)| MergeMember {
                    crop: crop_of(*index),
                    align: *align,
                })
                .collect();
            // The head sits at the canvas origin.
            members[0].align = MergeAlign::Left;
            collapsed.regions.push(regions[head].clone());
            collapsed.members.push(members);
            // Non-merge regions inside the group's span re-insert.
            let end = group.last().map(|(index, _)| *index).unwrap_or(head);
            for (_inner, region) in regions
                .iter()
                .enumerate()
                .skip(head + 1)
                .take(end - head - 1)
            {
                if is_non_merge(region.class_id) {
                    collapsed.regions.push(region.clone());
                    collapsed.members.push(Vec::new());
                }
            }
            idx = end + 1;
        } else if let Some(ordinal) = group_ordinal {
            // A dissolved group (or a lone member): every member emits as
            // its own region; non-merge regions inside the span re-insert
            // (the official drops them there — see the module header).
            for (index, _) in &groups[ordinal] {
                collapsed.regions.push(regions[*index].clone());
                collapsed.members.push(Vec::new());
            }
            let start = groups[ordinal][0].0;
            let end = groups[ordinal]
                .last()
                .map(|(index, _)| *index)
                .unwrap_or(start);
            for (_inner, region) in regions
                .iter()
                .enumerate()
                .skip(start + 1)
                .take(end.saturating_sub(start + 1))
            {
                if is_non_merge(region.class_id) {
                    collapsed.regions.push(region.clone());
                    collapsed.members.push(Vec::new());
                }
            }
            idx = end + 1;
        } else {
            collapsed.regions.push(regions[idx].clone());
            collapsed.members.push(Vec::new());
            idx += 1;
        }
    }
    collapsed
}

fn union_box(prev: &Bbox, block: &Bbox) -> Bbox {
    [
        prev[0].min(block[0]),
        prev[1].min(block[1]),
        prev[2].max(block[2]),
        prev[3].max(block[3]),
    ]
}

fn aabb_pixels(quad: [[f64; 2]; 4], page: (u32, u32)) -> Bbox {
    let xs = [quad[0][0], quad[1][0], quad[2][0], quad[3][0]];
    let ys = [quad[0][1], quad[1][1], quad[2][1], quad[3][1]];
    let x0 = xs[0].min(xs[1]).min(xs[2]).min(xs[3]).floor().max(0.0);
    let y0 = ys[0].min(ys[1]).min(ys[2]).min(ys[3]).floor().max(0.0);
    let x1 = xs[0]
        .max(xs[1])
        .max(xs[2])
        .max(xs[3])
        .ceil()
        .min(f64::from(page.0));
    let y1 = ys[0]
        .max(ys[1])
        .max(ys[2])
        .max(ys[3])
        .ceil()
        .min(f64::from(page.1));
    [x0, y0, x1, y1]
}

/// Stitches member crops vertically on a white canvas with the recorded
/// per-step alignments — the port of the official `merge_images`
/// (`calc_merged_wh` semantics: the width is the running maximum, the
/// height the sum, with the official iterative x-offset simulation).
/// `members` includes the head at index 0 (its alignment is the canvas
/// origin and never read).
///
/// # Panics
///
/// When a member crop's byte length does not match its declared
/// width × height × 3 — the crops come from the rendered page, so they
/// match by construction.
#[must_use]
pub fn stitch(
    members: &[MergeMember],
    crops: &[(u32, u32, Vec<u8>)],
) -> Option<(u32, u32, Vec<u8>)> {
    if members.is_empty() || crops.len() != members.len() {
        return None;
    }
    let mut x_offsets = vec![0_u32; members.len()];
    let mut merged_w = crops[0].0;
    for step in 1..members.len() {
        let img2_w = crops[step].0;
        let step_w = merged_w.max(img2_w);
        let (x1, x2) = match members[step].align {
            MergeAlign::Center => ((step_w - merged_w) / 2, (step_w - img2_w) / 2),
            MergeAlign::Right => (step_w - merged_w, step_w - img2_w),
            MergeAlign::Left => (0, 0),
        };
        for offset in &mut x_offsets[..step] {
            *offset += x1;
        }
        x_offsets[step] = x2;
        merged_w = step_w;
    }
    let total_h: u32 = crops.iter().map(|(_, h, _)| *h).sum();
    let w_usize = usize::try_from(merged_w).unwrap_or(usize::MAX / 4);
    let mut canvas = vec![
        255_u8;
        w_usize
            .checked_mul(usize::try_from(total_h).unwrap_or(0))
            .unwrap_or(0)
            .checked_mul(3)
            .unwrap_or(0)
    ];
    let mut y_offset = 0_u32;
    for (index, (w, h, rgb)) in crops.iter().enumerate() {
        let (w, h) = (
            usize::try_from(*w).unwrap_or(0),
            usize::try_from(*h).unwrap_or(0),
        );
        let x = usize::try_from(x_offsets[index]).unwrap_or(0);
        let y = usize::try_from(y_offset).unwrap_or(0);
        if w > 0 && h > 0 {
            for row in 0..h {
                let dst_start = (y + row) * w_usize * 3 + x * 3;
                let src_start = row * w * 3;
                let src_end = src_start + w * 3;
                if src_end <= rgb.len() && dst_start + w * 3 <= canvas.len() {
                    canvas[dst_start..dst_start + w * 3].copy_from_slice(&rgb[src_start..src_end]);
                }
            }
        }
        y_offset += u32::try_from(h).unwrap_or(0);
    }
    Some((merged_w, total_h, canvas))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: usize = 22;
    const TITLE: usize = 13;
    const TABLE: usize = 21;
    const IMAGE: usize = 14;
    const PAGE: (u32, u32) = (2000, 2000);

    fn region(class_id: usize, x0: f64, y0: f64, x1: f64, y1: f64) -> Region {
        Region {
            candidate: 0,
            class_id,
            score: 0.9,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            rank: 0,
        }
    }

    fn slots_of(regions: &[Region]) -> CollapsedRegions {
        merge_regions(regions, "text", &["table", "image"], PAGE)
    }

    #[test]
    fn stacked_left_aligned_text_regions_merge() {
        // Two text paragraphs sharing the left edge (within ±5), a small gap.
        let regions = vec![
            region(TEXT, 100.0, 100.0, 900.0, 300.0),
            region(TEXT, 102.0, 310.0, 880.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.regions.len(), 1, "the head stands alone");
        let members = &collapsed.members[0];
        assert_eq!(members.len(), 2, "both regions fold into the head");
        assert_eq!(members[0].crop, [100, 100, 901, 301]);
        assert_eq!(members[1].crop, [102, 310, 881, 501]);
        assert_eq!(members[1].align, MergeAlign::Left);
    }

    #[test]
    fn side_by_side_text_columns_merge_with_center_alignment() {
        // A cross-column continuation: no horizontal projection overlap, a
        // <30%-of-width gutter, vertical overlap.
        let regions = vec![
            region(TEXT, 100.0, 100.0, 500.0, 300.0),
            region(TEXT, 560.0, 100.0, 960.0, 300.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.regions.len(), 1);
        let members = &collapsed.members[0];
        assert_eq!(members.len(), 2);
        assert_eq!(members[1].align, MergeAlign::Center);
    }

    #[test]
    fn a_title_breaks_the_chain() {
        let regions = vec![
            region(TEXT, 100.0, 100.0, 900.0, 300.0),
            region(TITLE, 100.0, 310.0, 900.0, 380.0),
            region(TEXT, 100.0, 390.0, 900.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        // All three stay separate: the title is never a merge participant
        // and it breaks the text chain between the paragraphs.
        assert_eq!(collapsed.members.iter().filter(|m| m.len() > 1).count(), 0);
        assert_eq!(collapsed.regions.len(), 3);
    }

    #[test]
    fn a_table_overlapping_the_union_vetoes_the_step() {
        let regions = vec![
            region(TEXT, 100.0, 100.0, 900.0, 300.0),
            region(TABLE, 400.0, 290.0, 700.0, 320.0),
            region(TEXT, 100.0, 310.0, 900.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.regions.len(), 3, "the veto keeps all three");
        assert_eq!(collapsed.members.iter().filter(|m| m.len() > 1).count(), 0);
    }

    #[test]
    fn a_wide_gap_breaks_the_stacked_condition() {
        // The vertical gap exceeds half of the member height.
        let regions = vec![
            region(TEXT, 100.0, 100.0, 900.0, 300.0),
            region(TEXT, 100.0, 460.0, 900.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.members.iter().filter(|m| m.len() > 1).count(), 0);
    }

    #[test]
    fn identical_edges_fail_the_alignment_xor() {
        // Both edges aligned (no XOR) — two same-width blocks stacked.
        let regions = vec![
            region(TEXT, 100.0, 100.0, 900.0, 300.0),
            region(TEXT, 100.0, 305.0, 900.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.members.iter().filter(|m| m.len() > 1).count(), 0);
    }

    #[test]
    fn a_tall_group_dissolves_by_the_aspect_guard() {
        // Three narrow stacked paragraphs: canvas 100 x 1200, aspect 12 >= 3.
        let regions = vec![
            region(TEXT, 100.0, 0.0, 200.0, 400.0),
            region(TEXT, 100.0, 400.0, 200.0, 800.0),
            region(TEXT, 100.0, 800.0, 200.0, 1200.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.regions.len(), 3, "dissolved into singletons");
        assert!(collapsed.members.iter().all(Vec::is_empty));
    }

    #[test]
    fn tables_and_titles_never_merge_but_pass_through_in_order() {
        let regions = vec![
            region(TABLE, 0.0, 0.0, 500.0, 200.0),
            region(TEXT, 100.0, 300.0, 900.0, 400.0),
            region(IMAGE, 0.0, 420.0, 300.0, 500.0),
        ];
        let collapsed = slots_of(&regions);
        assert_eq!(collapsed.regions.len(), 3);
        assert!(collapsed.members.iter().all(Vec::is_empty));
    }

    #[test]
    fn stitch_places_members_per_alignment_on_a_white_canvas() {
        // Member A 4 px wide, member B 6 px wide; right alignment puts A at
        // the canvas right edge.
        let members = vec![
            MergeMember {
                crop: [0, 0, 4, 2],
                align: MergeAlign::Left,
            },
            MergeMember {
                crop: [0, 0, 6, 3],
                align: MergeAlign::Right,
            },
        ];
        let crops = vec![
            (4_u32, 2_u32, vec![1_u8; 4 * 2 * 3]),
            (6, 3, vec![2_u8; 6 * 3 * 3]),
        ];
        let (w, h, canvas) = stitch(&members, &crops).expect("stitchable");
        assert_eq!((w, h), (6, 5));
        // A's rows shift right by (6-4)=2 px; the padded area stays white.
        assert_eq!(canvas[0], 255, "the padding column");
        assert_eq!(canvas[6], 1, "A's first pixel after the shift");
        assert_eq!(canvas[15], 1, "A's last pixel");
        assert_eq!(canvas[36], 2, "B's first pixel");
    }

    #[test]
    fn stitch_with_left_alignment_keeps_the_first_member_at_x0() {
        let members = vec![
            MergeMember {
                crop: [0, 0, 6, 2],
                align: MergeAlign::Left,
            },
            MergeMember {
                crop: [0, 0, 4, 3],
                align: MergeAlign::Left,
            },
        ];
        let crops = vec![
            (6_u32, 2_u32, vec![1_u8; 6 * 2 * 3]),
            (4, 3, vec![2_u8; 4 * 3 * 3]),
        ];
        let (w, h, canvas) = stitch(&members, &crops).expect("stitchable");
        assert_eq!((w, h), (6, 5));
        assert_eq!(canvas[0], 1);
        assert_eq!(canvas[36], 2, "B starts at x0 on the left");
        assert_eq!(canvas[66], 255, "B's right padding column");
    }
}

#[cfg(test)]
mod smoke_debug {
    use super::*;
    use crate::pipeline::merge::MergeMember;

    fn region(class_id: usize, x0: f64, y0: f64, x1: f64, y1: f64) -> Region {
        Region {
            candidate: 0,
            class_id,
            score: 0.9,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            rank: 0,
        }
    }

    #[test]
    fn debug_the_real_page_boxes() {
        // The boxes from the p34-smoke-mb page (audit crops, D-11 rule).
        let regions = vec![
            region(22, 729.0, 253.0, 854.0, 339.0),
            region(22, 257.0, 315.0, 1233.0, 1304.0),
            region(22, 253.0, 1354.0, 1391.0, 1584.0),
            region(5, 224.0, 2029.0, 1462.0, 2176.0),
        ];
        let collapsed = merge_regions(&regions, "text", &["image", "table"], (1463, 2177));
        assert_eq!(
            collapsed.regions.len(),
            3,
            "regions 1 and 2 merge: {} boxes {:?}",
            collapsed.regions.len(),
            collapsed
                .regions
                .iter()
                .map(|r| aabb_pixels(r.quad, (1463, 2177)))
                .collect::<Vec<_>>()
        );
        assert_eq!(collapsed.members[1].len(), 2, "the head folds region 2");
    }
}
