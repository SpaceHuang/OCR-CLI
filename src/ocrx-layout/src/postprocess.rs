//! Layout post-processing for the region-native page pipeline: threshold,
//! duplicate removal, the page-size image rule, large-class merging, the
//! overlap filter and the reading-order decoding — the steps the official
//! PaddleOCR-VL pipeline applies between layout detection and region
//! recognition — plus the crop rule the acceptance numbers were measured
//! with.
//!
//! Port of PaddleX code at commit `2528f22` of
//! <https://github.com/PaddlePaddle/PaddleX>:
//! `DetPostProcess` (`paddlex/inference/models/layout_analysis/processors.py`),
//! `filter_overlap_boxes` (`paddlex/inference/pipelines/paddleocr_vl/utils.py`)
//! and `compute_reading_order` (`paddlex/inference/pipelines/layout_parsing/utils.py`),
//! reached through the simulation script that transcribed them and set the
//! acceptance numbers (`spike/vl18-load/pvl-region-sim/scripts/sim_layout.py`).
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
//!
//! # Differences from upstream
//!
//! * Polygons are convex quads (Sutherland–Hodgman clipping instead of
//!   shapely).
//! * The filter geometry runs on the quad rounded to a tenth of a page
//!   pixel (the simulation serialized its boxes that way).
//! * The reading-order arithmetic is `f64` throughout (the simulation let
//!   NumPy accumulate the model's `f32` logits in `f32`; the golden cases
//!   confirm both agree).
//!
//! Every stage is checked against the simulation on the 237-page subset
//! plus three pages that exercise the page-size image rule
//! (`tests/fixtures/postprocess_cases.json`) and the reading order on 60
//! pages (`tests/fixtures/reading_order_cases.json`).

use crate::detector::LayoutDetections;

/// A point in page pixels.
pub type Point = [f64; 2];
/// A convex quadrilateral in page pixels, ordered around its centroid.
pub type Quad = [Point; 4];

/// One detector row that passed the threshold, ready for post-processing.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub class_id: usize,
    pub score: f32,
    /// Hull-ordered quad in page pixels (exact, not rounded).
    pub quad: Quad,
    /// The query whose `rel`/`roor` rows address this candidate.
    pub query_index: u32,
}

/// One region after post-processing, in reading order.
#[derive(Debug, Clone, PartialEq)]
pub struct Region {
    /// Index into the candidate list this region came from.
    pub candidate: usize,
    pub class_id: usize,
    pub score: f32,
    /// Exact hull-ordered quad in page pixels.
    pub quad: Quad,
    /// Reading-order rank (`0` = first): unique, dense over the regions.
    pub rank: u32,
}

/// The post-processing parameters. [`Default`] is the official
/// PaddleOCR-VL configuration; the class lists are owned so the values can
/// come from the layout model's manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct PostProcessConfig {
    /// Detection score threshold (rows at or below it are dropped).
    pub threshold: f32,
    /// NMS IoU threshold for same-class duplicates.
    pub nms_iou_same: f64,
    /// NMS IoU threshold for cross-class duplicates.
    pub nms_iou_diff: f64,
    /// The class a page-size image box belongs to.
    pub image_class_id: usize,
    /// A page-size image box covers more than this fraction of the page:
    /// portrait pages (`height >= width`).
    pub page_image_portrait: f64,
    /// … landscape pages.
    pub page_image_landscape: f64,
    /// Classes merged away when another kept box covers at least
    /// [`Self::large_covered`] of their area.
    pub large_class_ids: Vec<usize>,
    /// Coverage ratio that merges a large-class box.
    pub large_covered: f64,
    /// The class the overlap filter drops outright (`reference`).
    pub filter_drop_class_id: usize,
    /// Boxes whose axis-aligned width or height is below this many pixels
    /// are dropped.
    pub filter_min_side: f64,
    /// The class the inline rule applies to (`inline_formula`).
    pub filter_inline_class_id: usize,
    /// A box of that class overlapping another box by more than this
    /// fraction of the smaller area is dropped.
    pub filter_inline_overlap: f64,
    /// Overlap (fraction of the smaller area) above which the smaller of
    /// two boxes is dropped — unless the pair is exempt.
    pub filter_overlap: f64,
    /// Classes whose pairs are exempt from the generic overlap rule.
    pub filter_exempt_class_ids: Vec<usize>,
    /// The class that keeps such a pair exempt even when a third class is
    /// present (`table`).
    pub filter_exempt_with: usize,
}

impl Default for PostProcessConfig {
    fn default() -> Self {
        Self {
            threshold: 0.3,
            nms_iou_same: 0.6,
            nms_iou_diff: 0.98,
            image_class_id: 14,
            page_image_portrait: 0.93,
            page_image_landscape: 0.82,
            large_class_ids: vec![3, 5, 6, 15, 17],
            large_covered: 0.9,
            filter_drop_class_id: 18,
            filter_min_side: 6.0,
            filter_inline_class_id: 15,
            filter_inline_overlap: 0.5,
            filter_overlap: 0.7,
            filter_exempt_class_ids: vec![3, 14, 20, 21],
            filter_exempt_with: 21,
        }
    }
}

/// A layout post-processing error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostProcessError {
    /// A query index addresses no row/column of the logit matrices.
    QueryOutOfRange { query: u32, side: usize },
}

impl std::fmt::Display for PostProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueryOutOfRange { query, side } => {
                write!(
                    f,
                    "query index {query} is outside the {side}x{side} logit matrices"
                )
            }
        }
    }
}

impl std::error::Error for PostProcessError {}

// ---------------------------------------------------------------- quad geometry

/// Orders four points around their centroid by angle (ties keep input
/// order).
#[must_use]
pub fn hull_order(points: [Point; 4]) -> Quad {
    let mut cx = 0.0;
    let mut cy = 0.0;
    for [x, y] in points {
        cx += x;
        cy += y;
    }
    cx /= 4.0;
    cy /= 4.0;
    let angle = |p: Point| (p[1] - cy).atan2(p[0] - cx);
    let mut order = [0_usize, 1, 2, 3];
    order.sort_by(|&a, &b| {
        angle(points[a])
            .total_cmp(&angle(points[b]))
            .then(a.cmp(&b))
    });
    let mut quad = [[0.0; 2]; 4];
    for (slot, &index) in order.iter().enumerate() {
        quad[slot] = points[index];
    }
    quad
}

/// Rounds to a tenth of a pixel.
fn round_tenth(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// The quad the filter geometry runs on: a tenth of a pixel.
#[must_use]
pub fn geometry_quad(quad: &Quad) -> Quad {
    let mut rounded = [[0.0; 2]; 4];
    for (slot, point) in quad.iter().enumerate() {
        rounded[slot] = [round_tenth(point[0]), round_tenth(point[1])];
    }
    rounded
}

/// Area of a simple polygon (shoelace).
#[must_use]
pub fn poly_area(points: &[Point]) -> f64 {
    let mut sum = 0.0;
    for (index, [x1, y1]) in points.iter().enumerate() {
        let [x2, y2] = points[(index + 1) % points.len()];
        sum += x1 * y2 - x2 * y1;
    }
    sum.abs() / 2.0
}

/// Whether `point` lies on or to the left of the directed line
/// `edge_start → edge_end`.
fn inside(point: Point, edge_start: Point, edge_end: Point) -> bool {
    (edge_end[0] - edge_start[0]) * (point[1] - edge_start[1])
        - (edge_end[1] - edge_start[1]) * (point[0] - edge_start[0])
        >= 0.0
}

/// Intersection of the segment `from → to` with the infinite line
/// `edge_start → edge_end`; the segment end when the lines are parallel.
fn intersect(from: Point, to: Point, edge_start: Point, edge_end: Point) -> Point {
    // Line through `edge_start`/`edge_end`, segment `from`/`to`, in the
    // reference's parameter form.
    let (line_a, line_b, seg_a, seg_b) = (edge_start, edge_end, from, to);
    let denominator = (line_a[0] - line_b[0]) * (seg_a[1] - seg_b[1])
        - (line_a[1] - line_b[1]) * (seg_a[0] - seg_b[0]);
    if denominator.abs() < 1e-12 {
        return to;
    }
    let t = ((line_a[0] - seg_a[0]) * (seg_a[1] - seg_b[1])
        - (line_a[1] - seg_a[1]) * (seg_a[0] - seg_b[0]))
        / denominator;
    [
        line_a[0] + t * (line_b[0] - line_a[0]),
        line_a[1] + t * (line_b[1] - line_a[1]),
    ]
}

/// Sutherland–Hodgman: clips the convex `subject` by the convex `clipper`
/// (counter-clockwise).
#[must_use]
pub fn clip(subject: &[Point], clipper: &Quad) -> Vec<Point> {
    let mut out: Vec<Point> = subject.to_vec();
    for index in 0..clipper.len() {
        let edge_start = clipper[index];
        let edge_end = clipper[(index + 1) % clipper.len()];
        let input = out;
        out = Vec::new();
        if input.is_empty() {
            break;
        }
        let mut previous = input[input.len() - 1];
        for &current in &input {
            let current_inside = inside(current, edge_start, edge_end);
            let previous_inside = inside(previous, edge_start, edge_end);
            if current_inside {
                if !previous_inside {
                    out.push(intersect(previous, current, edge_start, edge_end));
                }
                out.push(current);
            } else if previous_inside {
                out.push(intersect(previous, current, edge_start, edge_end));
            }
            previous = current;
        }
    }
    out
}

/// Area of the intersection of two convex quads (0 when they do not
/// overlap).
#[must_use]
pub fn quads_intersection_area(a: &Quad, b: &Quad) -> f64 {
    poly_area(&clip(a, b))
}

/// Intersection-over-union of two convex quads.
#[must_use]
pub fn iou_quad(a: &Quad, b: &Quad) -> f64 {
    let intersection = quads_intersection_area(a, b);
    let union = poly_area(a) + poly_area(b) - intersection;
    if union > 0.0 {
        intersection / union
    } else {
        0.0
    }
}

/// `[x0, y0, x1, y1]` of a polygon's axis-aligned bounding box.
#[must_use]
pub fn aabb(points: &[Point]) -> [f64; 4] {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for &[x, y] in points {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    [x0, y0, x1, y1]
}

/// The crop rectangle of a region (plan D-11): the bounding box of the
/// exact quad with one extra pixel on the right and bottom, floored/ceiled
/// to whole pixels and clamped to the page. `None` when the crop would be
/// smaller than 2×2 pixels.
#[must_use]
pub fn crop_rect(quad: &Quad, page_width: u32, page_height: u32) -> Option<[u32; 4]> {
    let [x0, y0, x1, y1] = aabb(quad);
    let clamp = |value: f64, high: u32| -> u32 {
        if value <= 0.0 {
            0
        } else if value >= f64::from(high) {
            high
        } else {
            value as u32
        }
    };
    let left = clamp(x0.floor(), page_width);
    let top = clamp(y0.floor(), page_height);
    let right = clamp((x1 + 1.0).ceil(), page_width);
    let bottom = clamp((y1 + 1.0).ceil(), page_height);
    (right.saturating_sub(left) >= 2 && bottom.saturating_sub(top) >= 2)
        .then_some([left, top, right, bottom])
}

/// The official PaddleX crop rule (`_page_region`, commit `2528f22`):
/// `max(0, int(v))` on every edge — plain truncation, no expansion — with
/// the Python slice's exclusive end (the pixel range is
/// `[floor(y0), floor(y1)) x [floor(x0), floor(x1))`). Region-native
/// plan D-11 keeps the +1 rule as the default; this variant exists for
/// the D-11 comparison arm.
#[must_use]
pub fn crop_rect_official(quad: &Quad, page_width: u32, page_height: u32) -> Option<[u32; 4]> {
    let [x0, y0, x1, y1] = aabb(quad);
    let clamp = |value: f64, high: u32| -> u32 {
        if value <= 0.0 {
            0
        } else if value >= f64::from(high) {
            high
        } else {
            value as u32
        }
    };
    let left = clamp(x0.trunc(), page_width);
    let top = clamp(y0.trunc(), page_height);
    let right = clamp(x1.trunc(), page_width);
    let bottom = clamp(y1.trunc(), page_height);
    (right.saturating_sub(left) >= 2 && bottom.saturating_sub(top) >= 2)
        .then_some([left, top, right, bottom])
}

// ------------------------------------------------------------ filter pipeline

/// Thresholds the detector output into candidates: rows with a score above
/// the threshold, hull-ordered, in model order.
///
/// # Errors
///
/// [`PostProcessError::QueryOutOfRange`] when a row's query index is
/// outside the logit matrices.
pub fn threshold(
    detections: &LayoutDetections,
    config: &PostProcessConfig,
) -> Result<Vec<Candidate>, PostProcessError> {
    let mut candidates = Vec::new();
    for row in &detections.rows {
        // Strictly above the threshold; a non-finite score never passes.
        if !row.score.is_finite() || row.score <= config.threshold {
            continue;
        }
        if usize::try_from(row.query_index).unwrap_or(usize::MAX) >= detections.side {
            return Err(PostProcessError::QueryOutOfRange {
                query: row.query_index,
                side: detections.side,
            });
        }
        candidates.push(Candidate {
            class_id: row.class_id,
            score: row.score,
            quad: hull_order(row.quad.map(|[x, y]| [f64::from(x), f64::from(y)])),
            query_index: row.query_index,
        });
    }
    Ok(candidates)
}

/// Score-ordered greedy NMS over quad IoU: a lower-scored box overlapping a
/// kept box by the same-class threshold (or the cross-class one) is
/// dropped. Returns the kept candidate indexes in kept order.
#[must_use]
pub fn nms(candidates: &[Candidate], config: &PostProcessConfig) -> Vec<usize> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        candidates[b]
            .score
            .partial_cmp(&candidates[a].score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    let quads: Vec<Quad> = candidates
        .iter()
        .map(|candidate| geometry_quad(&candidate.quad))
        .collect();
    let mut kept = Vec::new();
    while !order.is_empty() {
        let current = order.remove(0);
        kept.push(current);
        order.retain(|&other| {
            let threshold = if candidates[current].class_id == candidates[other].class_id {
                config.nms_iou_same
            } else {
                config.nms_iou_diff
            };
            iou_quad(&quads[current], &quads[other]) < threshold
        });
    }
    kept
}

/// Drops page-size `image` boxes unless they are the only boxes left.
#[must_use]
pub fn drop_page_size_images(
    candidates: &[Candidate],
    kept: &[usize],
    page_width: u32,
    page_height: u32,
    config: &PostProcessConfig,
) -> Vec<usize> {
    let (width, height) = (f64::from(page_width), f64::from(page_height));
    let area_threshold = if width > height {
        config.page_image_landscape
    } else {
        config.page_image_portrait
    };
    let large: Vec<usize> = kept
        .iter()
        .copied()
        .filter(|&index| {
            candidates[index].class_id == config.image_class_id
                && poly_area(&geometry_quad(&candidates[index].quad))
                    > area_threshold * width * height
        })
        .collect();
    if !large.is_empty() && large.len() != kept.len() {
        return kept
            .iter()
            .copied()
            .filter(|index| !large.contains(index))
            .collect();
    }
    kept.to_vec()
}

/// Merges away a large-class box that another kept box covers almost
/// entirely.
#[must_use]
pub fn merge_large(
    candidates: &[Candidate],
    kept: &[usize],
    config: &PostProcessConfig,
) -> Vec<usize> {
    kept.iter()
        .copied()
        .filter(|&index| {
            if !config.large_class_ids.contains(&candidates[index].class_id) {
                return true;
            }
            let quad = geometry_quad(&candidates[index].quad);
            let area = poly_area(&quad);
            !(area > 0.0
                && kept.iter().any(|&other| {
                    other != index
                        && quads_intersection_area(&quad, &geometry_quad(&candidates[other].quad))
                            / area
                            >= config.large_covered
                }))
        })
        .collect()
}

/// The overlap filter on the kept subset: drops the `reference` class,
/// tiny boxes, and the smaller box of heavy overlaps.
#[must_use]
pub fn filter_boxes(
    candidates: &[Candidate],
    kept: &[usize],
    config: &PostProcessConfig,
) -> Vec<usize> {
    let kept: Vec<usize> = kept
        .iter()
        .copied()
        .filter(|&index| candidates[index].class_id != config.filter_drop_class_id)
        .collect();
    let quads: Vec<Quad> = kept
        .iter()
        .map(|&index| geometry_quad(&candidates[index].quad))
        .collect();
    let areas: Vec<f64> = quads.iter().map(|quad| poly_area(quad)).collect();
    let mut dropped = vec![false; candidates.len()];
    for (position, &index) in kept.iter().enumerate() {
        let [x0, y0, x1, y1] = aabb(&quads[position]);
        if x1 - x0 < config.filter_min_side || y1 - y0 < config.filter_min_side {
            dropped[index] = true;
        }
    }
    for x in 0..kept.len() {
        for y in x + 1..kept.len() {
            let (i, j) = (kept[x], kept[y]);
            if dropped[i] || dropped[j] {
                continue;
            }
            let small = areas[x].min(areas[y]);
            let overlap = if small > 0.0 {
                quads_intersection_area(&quads[x], &quads[y]) / small
            } else {
                0.0
            };
            let li = candidates[i].class_id;
            let lj = candidates[j].class_id;
            if li == config.filter_inline_class_id || lj == config.filter_inline_class_id {
                if overlap > config.filter_inline_overlap {
                    if li == config.filter_inline_class_id {
                        dropped[i] = true;
                    }
                    if lj == config.filter_inline_class_id {
                        dropped[j] = true;
                    }
                    continue;
                }
            }
            if overlap > config.filter_overlap {
                let mut labels = [li, lj];
                labels.sort_unstable();
                let hits_exempt = labels
                    .iter()
                    .any(|label| config.filter_exempt_class_ids.contains(label));
                if labels[0] != labels[1] && hits_exempt {
                    let both_exempt = labels
                        .iter()
                        .all(|label| config.filter_exempt_class_ids.contains(label));
                    if !labels.contains(&config.filter_exempt_with) || both_exempt {
                        continue;
                    }
                }
                if areas[x] >= areas[y] {
                    dropped[j] = true;
                } else {
                    dropped[i] = true;
                }
            }
        }
    }
    kept.into_iter().filter(|&index| !dropped[index]).collect()
}

/// The full chain over one page — threshold → NMS → page-size image rule →
/// large-class merge → overlap filter — with the reading order. Regions
/// come back sorted by `(rank, candidate index)`.
///
/// # Errors
///
/// [`PostProcessError::QueryOutOfRange`] as for [`threshold`] and
/// [`compute_reading_order`].
pub fn post_process(
    detections: &LayoutDetections,
    page_width: u32,
    page_height: u32,
    config: &PostProcessConfig,
) -> Result<Vec<Region>, PostProcessError> {
    let candidates = threshold(detections, config)?;
    let kept = nms(&candidates, config);
    let kept = drop_page_size_images(&candidates, &kept, page_width, page_height, config);
    let kept = merge_large(&candidates, &kept, config);
    let kept = filter_boxes(&candidates, &kept, config);
    let queries: Vec<u32> = candidates.iter().map(|c| c.query_index).collect();
    let ranks =
        compute_reading_order(&queries, &detections.rel, &detections.roor, detections.side)?;
    let mut regions: Vec<Region> = kept
        .into_iter()
        .map(|index| Region {
            candidate: index,
            class_id: candidates[index].class_id,
            score: candidates[index].score,
            quad: candidates[index].quad,
            rank: ranks[index],
        })
        .collect();
    regions.sort_by_key(|region| (region.rank, region.candidate));
    Ok(regions)
}

// ------------------------------------------------------------ reading order

fn sigmoid_stable(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        x.exp() / (1.0 + x.exp())
    }
}

/// Depth-first search for a directed cycle; returns the cycle's nodes in
/// walk order.
fn find_cycle(n: usize, edges: &[(usize, usize, f64)]) -> Option<Vec<usize>> {
    let mut graph: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(i, j, _) in edges {
        graph[i].push(j);
    }
    let mut visited = vec![false; n];
    let mut on_stack = vec![false; n];
    let mut path: Vec<usize> = Vec::new();

    fn dfs(
        vertex: usize,
        graph: &[Vec<usize>],
        visited: &mut [bool],
        on_stack: &mut [bool],
        path: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        visited[vertex] = true;
        on_stack[vertex] = true;
        path.push(vertex);
        for &neighbor in &graph[vertex] {
            if !visited[neighbor] {
                if let Some(cycle) = dfs(neighbor, graph, visited, on_stack, path) {
                    return Some(cycle);
                }
            } else if on_stack[neighbor] {
                let start = path.iter().position(|&node| node == neighbor)?;
                return Some(path[start..].to_vec());
            }
        }
        path.pop();
        on_stack[vertex] = false;
        None
    }

    for node in 0..n {
        if !visited[node] {
            path.clear();
            if let Some(cycle) = dfs(node, &graph, &mut visited, &mut on_stack, &mut path) {
                return Some(cycle);
            }
        }
    }
    None
}

/// Removes the least confident edge of every directed cycle until the edge
/// set is acyclic. Returns the remaining edges in their original order.
fn remove_cycles(n: usize, edges: &[(usize, usize, f64)]) -> Vec<(usize, usize)> {
    let mut edges: Vec<(usize, usize, f64)> = edges.to_vec();
    while let Some(cycle) = find_cycle(n, &edges) {
        let mut least_confident: Option<(usize, usize, f64)> = None;
        for (position, &i) in cycle.iter().enumerate() {
            let j = cycle[(position + 1) % cycle.len()];
            if let Some(&(_, _, confidence)) = edges.iter().find(|edge| edge.0 == i && edge.1 == j)
            {
                let is_lower = least_confident.is_none_or(|(_, _, best)| confidence < best);
                if is_lower {
                    least_confident = Some((i, j, confidence));
                }
            }
        }
        let Some((i, j, _)) = least_confident else {
            break;
        };
        let position = edges
            .iter()
            .position(|&(a, b, _)| a == i && b == j)
            .expect("the cycle edge is in the edge set");
        edges.remove(position);
    }
    edges.into_iter().map(|(i, j, _)| (i, j)).collect()
}

/// Weakly connected components over the edge set; members ascending,
/// components in order of their first member.
fn components(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for &(i, j) in edges {
        let (a, b) = (find(&mut parent, i), find(&mut parent, j));
        if a != b {
            parent[a] = b;
        }
    }
    let mut roots: Vec<usize> = Vec::new();
    let mut components: Vec<Vec<usize>> = Vec::new();
    for node in 0..n {
        let root = find(&mut parent, node);
        match roots.iter().position(|&r| r == root) {
            Some(position) => components[position].push(node),
            None => {
                roots.push(root);
                components.push(vec![node]);
            }
        }
    }
    components
}

/// Kahn's algorithm with a voted tie-break: among the in-degree-0
/// candidates, the one whose relation scores against the other candidates
/// sum highest goes first (ties: the smaller index). The tie test is an
/// exact float comparison on purpose — it mirrors the reference, where
/// equal sums are the only ties that occur.
#[allow(clippy::float_cmp)]
fn topological_sort(n: usize, edges: &[(usize, usize)], scores: &[Vec<f64>]) -> Vec<usize> {
    let mut in_degree = vec![0_usize; n];
    let mut graph: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(i, j) in edges {
        graph[i].push(j);
        in_degree[j] += 1;
    }
    let mut candidates: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut result = Vec::new();
    while !candidates.is_empty() {
        let best = if candidates.len() == 1 {
            candidates[0]
        } else {
            let mut best = 0;
            let mut best_score = -1.0_f64;
            for &c in &candidates {
                let score: f64 = candidates
                    .iter()
                    .filter(|&&other| other != c)
                    .map(|&other| scores[c][other])
                    .sum();
                if score > best_score || (score == best_score && c < best) {
                    best_score = score;
                    best = c;
                }
            }
            best
        };
        let position = candidates
            .iter()
            .position(|&c| c == best)
            .expect("the best candidate is a candidate");
        candidates.remove(position);
        result.push(best);
        for &neighbor in &graph[best] {
            in_degree[neighbor] -= 1;
            if in_degree[neighbor] == 0 {
                candidates.push(neighbor);
            }
        }
    }
    result
}

/// Reading order of `n` nodes from the `n × n` reading-order and relation
/// logits: position per node.
fn order_single(roor: &[Vec<f64>], rel: &[Vec<f64>]) -> Vec<usize> {
    let n = roor.len();
    let mut edges: Vec<(usize, usize, f64)> = Vec::new();
    for (i, row) in roor.iter().enumerate() {
        for (j, &value) in row.iter().enumerate() {
            if i != j && value > 0.0 {
                edges.push((i, j, value));
            }
        }
    }
    let dag = remove_cycles(n, &edges);
    let components = components(n, &dag);
    let scores: Vec<Vec<f64>> = rel
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .enumerate()
                .map(|(j, &value)| if i == j { 0.0 } else { sigmoid_stable(value) })
                .collect()
        })
        .collect();
    let votes: Vec<f64> = (0..n).map(|j| (0..n).map(|i| scores[i][j]).sum()).collect();
    let mut sequences: Vec<Vec<usize>> = Vec::with_capacity(components.len());
    for component in &components {
        if component.len() == 1 {
            sequences.push(vec![component[0]]);
            continue;
        }
        let local_index = |node: usize| component.binary_search(&node).expect("member");
        let local_edges: Vec<(usize, usize)> = dag
            .iter()
            .filter(|(u, v)| {
                component.binary_search(u).is_ok() && component.binary_search(v).is_ok()
            })
            .map(|(u, v)| (local_index(*u), local_index(*v)))
            .collect();
        let local: Vec<Vec<f64>> = component
            .iter()
            .map(|&r| component.iter().map(|&c| scores[r][c]).collect())
            .collect();
        let sequence = topological_sort(component.len(), &local_edges, &local);
        sequences.push(sequence.into_iter().map(|x| component[x]).collect());
    }
    // Components in order of their members' mean vote (ties: first
    // defined), then each component's sequence concatenated.
    let mut ranked: Vec<(f64, usize)> = components
        .iter()
        .enumerate()
        .map(|(ci, component)| {
            let mean = component.iter().map(|&x| votes[x]).sum::<f64>() / component.len() as f64;
            (mean, ci)
        })
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut order = Vec::with_capacity(n);
    for &(_, ci) in &ranked {
        order.extend_from_slice(&sequences[ci]);
    }
    let mut position = vec![0_usize; n];
    for (rank, &node) in order.iter().enumerate() {
        position[node] = rank;
    }
    position
}

/// Reading-order ranks for the thresholded rows, from the model's reading-
/// order (`roor`) and relation (`rel`) logits. `queries` addresses the
/// `side × side` matrices (row-major); several rows may share a query.
///
/// # Errors
///
/// [`PostProcessError::QueryOutOfRange`] for a query outside the matrices.
pub fn compute_reading_order(
    queries: &[u32],
    rel: &[f32],
    roor: &[f32],
    side: usize,
) -> Result<Vec<u32>, PostProcessError> {
    let rel: Vec<f64> = rel.iter().map(|value| f64::from(*value)).collect();
    let roor: Vec<f64> = roor.iter().map(|value| f64::from(*value)).collect();
    compute_reading_order_f64(queries, &rel, &roor, side)
}

/// [`compute_reading_order`] over `f64` logits (the golden cases carry the
/// model's logits as decimals).
///
/// # Panics
///
/// Never: every query is validated before it indexes anything.
///
/// # Errors
///
/// [`PostProcessError::QueryOutOfRange`] for a query outside the matrices.
pub fn compute_reading_order_f64(
    queries: &[u32],
    rel: &[f64],
    roor: &[f64],
    side: usize,
) -> Result<Vec<u32>, PostProcessError> {
    for &query in queries {
        if usize::try_from(query).unwrap_or(usize::MAX) >= side {
            return Err(PostProcessError::QueryOutOfRange { query, side });
        }
    }
    if queries.len() <= 1 {
        return Ok(vec![0; queries.len()]);
    }
    let mut unique: Vec<usize> = queries.iter().map(|&q| q as usize).collect();
    unique.sort_unstable();
    unique.dedup();
    let n = unique.len();
    let at = |matrix: &[f64], a: usize, b: usize| matrix[unique[a] * side + unique[b]];
    let sub = |matrix: &[f64]| -> Vec<Vec<f64>> {
        (0..n)
            .map(|a| (0..n).map(|b| at(matrix, a, b)).collect())
            .collect()
    };
    let position = order_single(&sub(roor), &sub(rel));
    Ok(queries
        .iter()
        .map(|&query| {
            let local = unique
                .binary_search(&(query as usize))
                .expect("validated above");
            u32::try_from(position[local]).unwrap_or(u32::MAX)
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    fn quad(x: f64, y: f64, w: f64, h: f64) -> Quad {
        [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
    }

    fn candidate(class_id: usize, score: f32, quad: Quad, query_index: u32) -> Candidate {
        Candidate {
            class_id,
            score,
            quad,
            query_index,
        }
    }

    #[test]
    fn hull_order_sorts_by_angle_around_the_centroid() {
        // Image coordinates grow downwards, so increasing atan2 angle is
        // clockwise on the page: top-left, top-right, bottom-right,
        // bottom-left.
        let ordered = hull_order([[10.0, 10.0], [0.0, 0.0], [0.0, 10.0], [10.0, 0.0]]);
        assert_eq!(
            ordered,
            [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]
        );
    }

    #[test]
    fn quad_geometry_matches_hand_computed_values() {
        let a = quad(0.0, 0.0, 10.0, 10.0);
        let b = quad(5.0, 5.0, 10.0, 10.0);
        assert_eq!(poly_area(&a), 100.0);
        assert_eq!(quads_intersection_area(&a, &b), 25.0);
        assert!((iou_quad(&a, &b) - 25.0 / 175.0).abs() < 1e-12);
        assert_eq!(
            quads_intersection_area(&a, &quad(20.0, 20.0, 5.0, 5.0)),
            0.0
        );
        assert_eq!(aabb(&a), [0.0, 0.0, 10.0, 10.0]);
        // A rotated square inside another: the intersection is the inner one.
        let inner = [[5.0, 0.0], [10.0, 5.0], [5.0, 10.0], [0.0, 5.0]];
        assert!((quads_intersection_area(&a, &inner) - 50.0).abs() < 1e-9);
        assert_eq!(
            geometry_quad(&[[1.25, 2.04], [3.0, 4.0], [5.0, 6.0], [7.0, 8.0]])[0],
            [1.3, 2.0]
        );
    }

    #[test]
    fn crop_rect_follows_the_d11_rule() {
        // floor x0/y0, ceil x1+1/y1+1, clamped to the page.
        assert_eq!(
            crop_rect(&quad(10.2, 20.7, 99.6, 49.2), 1000, 500),
            Some([10, 20, 111, 71])
        );
        assert_eq!(
            crop_rect(&quad(-5.0, -5.0, 2000.0, 2000.0), 100, 100),
            Some([0, 0, 100, 100])
        );
        // A degenerate box is smaller than 2x2 even with the extra pixel.
        assert_eq!(crop_rect(&quad(10.0, 10.0, 0.0, 0.0), 100, 100), None);
        assert_eq!(
            crop_rect(&quad(0.0, 0.0, 0.5, 0.5), 100, 100),
            Some([0, 0, 2, 2])
        );
    }

    #[test]
    fn nms_keeps_the_higher_scored_duplicate_per_class_threshold() {
        let config = PostProcessConfig::default();
        let candidates = vec![
            candidate(22, 0.6, quad(0.0, 0.0, 10.0, 10.0), 0),
            candidate(22, 0.9, quad(1.0, 0.0, 10.0, 10.0), 1),
            // Same geometry but another class: the cross-class threshold is
            // 0.98 and IoU 90/110 keeps it.
            candidate(21, 0.8, quad(0.0, 0.0, 10.0, 10.0), 2),
            candidate(22, 0.5, quad(100.0, 100.0, 5.0, 5.0), 3),
        ];
        assert_eq!(nms(&candidates, &config), [1, 2, 3]);
        // Equal scores keep model order.
        let tie = vec![
            candidate(22, 0.7, quad(0.0, 0.0, 10.0, 10.0), 0),
            candidate(22, 0.7, quad(100.0, 0.0, 10.0, 10.0), 1),
        ];
        assert_eq!(nms(&tie, &config), [0, 1]);
    }

    #[test]
    fn page_size_images_are_dropped_unless_they_are_everything_left() {
        let config = PostProcessConfig::default();
        let page_image = candidate(14, 0.9, quad(0.0, 0.0, 980.0, 980.0), 0);
        // Portrait page (height >= width): the threshold is 0.93.
        let text = candidate(22, 0.8, quad(0.0, 0.0, 10.0, 10.0), 1);
        let candidates = vec![page_image.clone(), text.clone()];
        assert_eq!(
            drop_page_size_images(&candidates, &[0, 1], 1000, 1000, &config),
            [1]
        );
        // Below the portrait threshold the image stays.
        let smaller = candidate(14, 0.9, quad(0.0, 0.0, 900.0, 1000.0), 0);
        assert_eq!(
            drop_page_size_images(
                &[smaller.clone(), text.clone()],
                &[0, 1],
                1000,
                1000,
                &config
            ),
            [0, 1]
        );
        // The only box left is never dropped.
        assert_eq!(
            drop_page_size_images(&[page_image], &[0], 1000, 1000, &config),
            [0]
        );
    }

    #[test]
    fn large_classes_merge_when_almost_covered() {
        let config = PostProcessConfig::default();
        let candidates = vec![
            candidate(6, 0.9, quad(0.0, 0.0, 100.0, 20.0), 0),
            candidate(22, 0.9, quad(0.0, 0.0, 100.0, 25.0), 1),
            candidate(6, 0.9, quad(0.0, 100.0, 100.0, 20.0), 2),
        ];
        assert_eq!(merge_large(&candidates, &[0, 1, 2], &config), [1, 2]);
        // Exactly 90% covered still merges; 87.5% does not.
        let candidates = vec![
            candidate(5, 0.9, quad(0.0, 0.0, 40.0, 25.0), 0),
            candidate(22, 0.9, quad(0.0, 0.0, 36.0, 25.0), 1),
            candidate(5, 0.9, quad(0.0, 200.0, 40.0, 25.0), 2),
            candidate(22, 0.9, quad(0.0, 200.0, 35.0, 25.0), 3),
        ];
        assert_eq!(merge_large(&candidates, &[0, 1, 2, 3], &config), [1, 2, 3]);
    }

    #[test]
    fn overlap_filter_applies_every_rule() {
        let config = PostProcessConfig::default();
        // `reference` goes; tiny boxes go; the smaller of two heavily
        // overlapping boxes goes.
        let candidates = vec![
            candidate(18, 0.9, quad(0.0, 0.0, 50.0, 50.0), 0),
            candidate(22, 0.9, quad(0.0, 0.0, 4.0, 40.0), 1),
            candidate(22, 0.9, quad(100.0, 100.0, 40.0, 40.0), 2),
            candidate(22, 0.9, quad(105.0, 105.0, 40.0, 40.0), 3),
            candidate(15, 0.9, quad(300.0, 300.0, 30.0, 10.0), 4),
            candidate(22, 0.9, quad(300.0, 300.0, 30.0, 12.0), 5),
        ];
        assert_eq!(
            filter_boxes(&candidates, &[0, 1, 2, 3, 4, 5], &config),
            [2, 5]
        );
        // table x image pairs are exempt from the generic rule.
        let candidates = vec![
            candidate(21, 0.9, quad(0.0, 0.0, 40.0, 40.0), 0),
            candidate(14, 0.9, quad(2.0, 2.0, 38.0, 38.0), 1),
            candidate(22, 0.9, quad(2.0, 2.0, 38.0, 38.0), 2),
        ];
        assert_eq!(filter_boxes(&candidates, &[0, 1, 2], &config), [0, 1]);
    }

    #[test]
    fn reading_order_follows_the_roor_edges_and_the_rel_votes() {
        // Three queries in a chain 0 -> 1 -> 2 carry roor; relation votes
        // break the tie at the start.
        let rel = vec![0.0, 3.0, -1.0, -3.0, 0.0, 2.0, 1.0, -2.0, 0.0];
        let roor = vec![0.0, 5.0, -5.0, -5.0, 0.0, 5.0, -5.0, -5.0, 0.0];
        assert_eq!(
            compute_reading_order(&[0, 1, 2], &rel, &roor, 3).unwrap(),
            [0, 1, 2]
        );
        assert_eq!(
            compute_reading_order(&[2, 1, 0], &rel, &roor, 3).unwrap(),
            [2, 1, 0]
        );
        // A cycle loses its least confident edge: 0 -> 1 (5), 1 -> 2 (5), 2 -> 0 (1) drops 2 -> 0.
        let cyclic = vec![0.0, 5.0, 1.0, -1.0, 0.0, 5.0, -1.0, -1.0, 0.0];
        assert_eq!(
            compute_reading_order(&[0, 1, 2], &rel, &cyclic, 3).unwrap(),
            [0, 1, 2]
        );
        // Two rows sharing a query share a rank.
        assert_eq!(
            compute_reading_order(&[1, 1], &rel, &roor, 3).unwrap(),
            [0, 0]
        );
        assert_eq!(
            compute_reading_order(&[4], &rel, &roor, 3),
            Err(PostProcessError::QueryOutOfRange { query: 4, side: 3 })
        );
        assert_eq!(
            compute_reading_order(&[], &rel, &roor, 3).unwrap(),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn reading_order_orders_components_by_mean_vote() {
        // Nodes 0,1 form a component (edge 0 -> 1), nodes 2,3 another
        // (edge 3 -> 2); relation votes make the second component come
        // first.
        let rel = vec![
            0.0, 0.0, -9.0, -9.0, //
            0.0, 0.0, -9.0, -9.0, //
            9.0, 9.0, 0.0, 0.0, //
            9.0, 9.0, 0.0, 0.0,
        ];
        let roor = vec![
            0.0, 5.0, -5.0, -5.0, //
            -5.0, 0.0, -5.0, -5.0, //
            -5.0, -5.0, 0.0, -5.0, //
            -5.0, -5.0, 5.0, 0.0,
        ];
        assert_eq!(
            compute_reading_order(&[0, 1, 2, 3], &rel, &roor, 4).unwrap(),
            [2, 3, 1, 0]
        );
    }
}
