//! Golden tests for the layout post-processing port: every filter stage,
//! the crop rule and the reading order against the simulation that set the
//! region-native acceptance numbers (PaddleX transcribed to Python and run
//! on the benchmark images with the pinned ONNX model).

use std::path::PathBuf;

use ocrx_layout::postprocess::{
    Candidate, PostProcessConfig, compute_reading_order_f64, crop_rect, drop_page_size_images,
    filter_boxes, merge_large, nms,
};
use serde_json::Value;

fn fixture(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).expect("fixture is in the repository"))
        .expect("fixture is a JSON array")
}

fn indices(value: &Value) -> Vec<usize> {
    value
        .as_array()
        .expect("index array")
        .iter()
        .map(|v| v.as_u64().expect("index") as usize)
        .collect()
}

fn quad(value: &Value) -> [[f64; 2]; 4] {
    let mut quad = [[0.0; 2]; 4];
    for (slot, point) in value.as_array().expect("quad").iter().enumerate() {
        let point: Vec<f64> = point
            .as_array()
            .expect("point")
            .iter()
            .map(|c| c.as_f64().expect("coordinate"))
            .collect();
        quad[slot] = [point[0], point[1]];
    }
    quad
}

#[test]
fn reading_order_matches_the_simulation() {
    let cases = fixture("reading_order_cases.json");
    let mut checked = 0;
    let mut mismatches = Vec::new();
    for case in &cases {
        // The fixture rounds the logit submatrices to four decimals; the
        // exporter flags the pages whose ranks survive that rounding.
        if case["ranks_rounded_stable"] != Value::Bool(true) {
            continue;
        }
        let queries: Vec<u32> = case["qi"]
            .as_array()
            .expect("qi")
            .iter()
            .map(|q| q.as_u64().expect("query") as u32)
            .collect();
        let matrix = |key: &str| -> Vec<f64> {
            case[key]
                .as_array()
                .expect("matrix")
                .iter()
                .flat_map(|row| {
                    row.as_array()
                        .expect("row")
                        .iter()
                        .map(|v| v.as_f64().expect("logit"))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let rel = matrix("rel");
        let roor = matrix("roor");
        let side = case["rel"].as_array().expect("matrix").len();
        let ranks =
            compute_reading_order_f64(&queries, &rel, &roor, side).expect("queries in range");
        let expected: Vec<u32> = case["ranks"]
            .as_array()
            .expect("ranks")
            .iter()
            .map(|r| r.as_u64().expect("rank") as u32)
            .collect();
        if ranks != expected {
            mismatches.push(format!(
                "{}: got {ranks:?} expected {expected:?}",
                case["image"].as_str().unwrap_or("?")
            ));
        }
        checked += 1;
    }
    assert!(checked >= 50, "only {checked} stable cases");
    assert!(
        mismatches.is_empty(),
        "{} of {checked} pages differ: {mismatches:#?}",
        mismatches.len()
    );
}

#[test]
fn filter_chain_and_crops_match_the_simulation() {
    let config = PostProcessConfig::default();
    let cases = fixture("postprocess_cases.json");
    assert!(cases.len() >= 200, "only {} pages", cases.len());
    let mut stage_changes = [0_usize; 3];
    for case in &cases {
        let image = case["image"].as_str().expect("image").to_owned();
        let size: Vec<u32> = case["size"]
            .as_array()
            .expect("size")
            .iter()
            .map(|v| v.as_u64().expect("pixels") as u32)
            .collect();
        let (width, height) = (size[0], size[1]);
        let candidates: Vec<Candidate> = case["boxes"]
            .as_array()
            .expect("boxes")
            .iter()
            .map(|b| Candidate {
                class_id: b["cls"].as_u64().expect("cls") as usize,
                score: b["score"].as_f64().expect("score") as f32,
                quad: quad(&b["quad_exact"]),
                query_index: b["qi"].as_u64().expect("qi") as u32,
            })
            .collect();

        let kept_nms = nms(&candidates, &config);
        assert_eq!(kept_nms, indices(&case["kept_nms"]), "nms {image}");
        let kept_drop = drop_page_size_images(&candidates, &kept_nms, width, height, &config);
        assert_eq!(
            kept_drop,
            indices(&case["kept_drop"]),
            "page-size images {image}"
        );
        stage_changes[0] += usize::from(kept_drop.len() != kept_nms.len());
        let kept_merge = merge_large(&candidates, &kept_drop, &config);
        assert_eq!(kept_merge, indices(&case["kept_merge"]), "merge {image}");
        stage_changes[1] += usize::from(kept_merge.len() != kept_drop.len());
        let kept = filter_boxes(&candidates, &kept_merge, &config);
        assert_eq!(kept, indices(&case["kept"]), "filter {image}");
        stage_changes[2] += usize::from(kept.len() != kept_merge.len());

        // The D-11 crop of every kept decodable box.
        for (index, expected) in case["crops"].as_object().expect("crops") {
            let index: usize = index.parse().expect("index key");
            let rect = crop_rect(&candidates[index].quad, width, height);
            match expected {
                Value::Null => assert_eq!(rect, None, "crop {image}#{index}"),
                expected => {
                    assert_eq!(
                        expected.as_array().expect("rect").len(),
                        4,
                        "crop {image}#{index}"
                    );
                    let expected: [u32; 4] = std::array::from_fn(|k| {
                        expected.as_array().expect("rect")[k]
                            .as_u64()
                            .expect("pixels") as u32
                    });
                    assert_eq!(rect, Some(expected), "crop {image}#{index}");
                }
            }
        }
    }
    // The stages are exercised, not vacuous: the 237-page subset alone
    // never drops a page-size image (three pages from the rest of the
    // benchmark are appended for that rule).
    let [drops, merges, filters] = stage_changes;
    assert!(
        drops >= 3 && merges >= 10 && filters >= 10,
        "drops {drops}, merges {merges}, filters {filters}"
    );
}
