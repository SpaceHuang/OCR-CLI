//! Golden tests against the region-pipeline simulation's fixtures.
//!
//! `fixtures/otsl_cases.json` holds 104 finished `Table Recognition:`
//! outputs from the OmniDocBench region decode, each with the HTML the
//! official PaddleX converter produced for it (`html_official`) and, for
//! contrast, the legacy renderer's output (`html_rust_current`).
//!
//! The expected values come from the simulation's Python port of PaddleX
//! `convert_otsl_to_html`. That port was cross-checked against the upstream
//! source itself (PaddleX `2528f22`, converter functions executed
//! unmodified): identical on all 104 cases. It is semantically the upstream
//! code but lays the HTML out with line breaks; the Rust port returns
//! upstream's compact form. The comparison removes exactly those layout
//! breaks, which cannot occur inside a cell because the renderer escapes
//! `<`. The one behaviour that differs from upstream — an empty data cell —
//! has no instance in the fixture and is covered by the unit tests.

use std::fs::File;
use std::path::Path;

use ocrx_otsl::{cell_tokens_to_html, otsl_to_html};
use serde_json::Value;

struct Case {
    image: String,
    otsl: String,
    html_official: String,
    html_rust_current: String,
}

fn cases() -> Vec<Case> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/otsl_cases.json");
    let json: Vec<Value> = serde_json::from_reader(File::open(&path).expect("fixture is readable"))
        .expect("fixture is a JSON array");
    assert_eq!(json.len(), 104, "fixture size is part of the contract");
    json.into_iter()
        .map(|case| Case {
            image: case["image"].as_str().expect("image").to_owned(),
            otsl: case["otsl"].as_str().expect("otsl").to_owned(),
            html_official: case["html_official"]
                .as_str()
                .expect("html_official")
                .to_owned(),
            html_rust_current: case["html_rust_current"]
                .as_str()
                .expect("html_rust_current")
                .to_owned(),
        })
        .collect()
}

/// Drops the Python port's layout breaks: after `<table>` and after every
/// `</tr>`.
fn compact(html: &str) -> String {
    html.replace("<table>\n", "<table>")
        .replace("</tr>\n", "</tr>")
}

#[test]
fn official_matches_the_simulation_on_every_case() {
    for case in &cases() {
        assert_eq!(
            otsl_to_html(&case.otsl),
            compact(&case.html_official),
            "{}",
            case.image
        );
    }
}

#[test]
fn legacy_renderer_is_unchanged_on_every_case() {
    for case in &cases() {
        assert_eq!(
            cell_tokens_to_html(&case.otsl),
            case.html_rust_current,
            "{}",
            case.image
        );
    }
}

#[test]
fn fixture_covers_what_the_official_port_adds() {
    let cases = cases();
    let with = |needle: &str| {
        cases
            .iter()
            .filter(|case| case.otsl.contains(needle))
            .count()
    };
    assert_eq!(with("<ucel>"), 33, "vertical continuation");
    assert_eq!(with("<xcel>"), 4, "two-way continuation");
    let spanning = cases
        .iter()
        .filter(|case| case.html_official.contains("rowspan"))
        .count();
    assert_eq!(spanning, 33, "cases with a rowspan");
}
