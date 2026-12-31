//! Page assembly: the decoded regions of one page, in reading order, become
//! the page's markdown. The per-block steps follow the official pipeline —
//! repetition truncation, delimiter normalization, OTSL to HTML — while the
//! per-label markdown shape (heading levels, line-break handling, display
//! formula blocks) is the configuration the acceptance numbers were
//! measured with; it is spelled out here as rules so a change is a one-line
//! edit with a test.

use ocrx_inference_api::RegionKind;

use super::labels::LabelPolicy;
use super::plan::RegionTask;
use super::truncation::truncate_repetitive_content;

/// Minimum content length (characters) before repetition truncation can
/// apply: tables vs everything else (upstream values).
const TABLE_TRUNCATION_MIN_COUNT: usize = 5000;
const BLOCK_TRUNCATION_MIN_COUNT: usize = 50;

/// Official delimiter normalization (PaddleX `paddleocr_vl/pipeline.py`,
/// commit `2528f22`, Copyright (c) 2024 PaddlePaddle Authors,
/// Apache-2.0): `\(...\)` becomes `$ ... $`, `\[...\]` becomes
/// `$$ ... $$`, applied only when the text carries both delimiters of a
/// pair; a `formula_number` block loses its dollars altogether.
#[must_use]
pub fn normalize_delimiters(text: &str, formula_number: bool) -> String {
    let parenthesized = text.contains("\\(") && text.contains("\\)");
    let bracketed = text.contains("\\[") && text.contains("\\]");
    if !parenthesized && !bracketed {
        return text.to_owned();
    }
    let mut text = text.replace('$', "");
    text = text
        .replace("\\(", " $ ")
        .replace("\\)", " $")
        .replace("\\[\\[", "\\[")
        .replace("\\]\\]", "\\]")
        .replace("\\[", " $$ ")
        .replace("\\]", " $$ ");
    if formula_number {
        text = text.replace('$', "");
    }
    text
}

/// Soft line breaks collapse (`-\n` → `""`, `\n` → `" "`): titles and the
/// collapsed classes.
fn collapse_soft_newlines(text: &str) -> String {
    text.replace("-\n", "").replace('\n', " ")
}

/// A display-formula block: the delimiters come off, the body goes between
/// `$$` on its own lines.
#[must_use]
pub fn formula_block(text: &str) -> String {
    let text = text.trim();
    let delimiters = ["\\[", "$$"];
    let closers = ["\\]", "$$"];
    let body = match delimiters.iter().find(|d| text.starts_with(**d)) {
        Some(open) if closers.iter().any(|c| text.ends_with(c)) && text.len() >= open.len() + 2 => {
            &text[open.len()..text.len() - 2]
        }
        _ => text,
    };
    let body = body.trim();
    let body = delimiters
        .iter()
        .find_map(|d| body.strip_prefix(d))
        .unwrap_or(body);
    let body = closers
        .iter()
        .find_map(|c| body.strip_suffix(c))
        .unwrap_or(body);
    format!("$$\n{}\n$$", body.trim())
}

/// The markdown of one decoded region, or `None` when it carries no
/// content. `raw` is the model output for the region's task. An empty
/// output yields no block for every kind — a blank formula crop is a
/// detection false positive, not an empty formula.
#[must_use]
pub fn block_markdown(task: &RegionTask, raw: &str, policy: &LabelPolicy) -> Option<String> {
    let min_count = if task.kind == RegionKind::Table {
        TABLE_TRUNCATION_MIN_COUNT
    } else {
        BLOCK_TRUNCATION_MIN_COUNT
    };
    let text = truncate_repetitive_content(raw, min_count);
    let text = normalize_delimiters(&text, task.class_id == policy.formula_number_class_id);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match task.kind {
        RegionKind::Table => {
            let html = ocrx_paddleocrvl::html::otsl_to_html(text)
                .replace("```html", "")
                .replace("```", "");
            let html = html.trim();
            (!html.is_empty()).then(|| html.to_owned())
        }
        RegionKind::Formula => Some(formula_block(text)),
        RegionKind::Text | RegionKind::Title => Some(match task.title_level {
            Some(level) => {
                let hashes = "#".repeat(usize::from(level));
                format!("{hashes} {}", collapse_soft_newlines(text))
            }
            None if task.class_id == policy.content_class_id => {
                text.replace("-\n", " \n").replace('\n', " \n")
            }
            None if policy.collapsed_class_ids.contains(&task.class_id) => {
                collapse_soft_newlines(text)
            }
            None => text.to_owned(),
        }),
    }
}

/// Joins the blocks of one page: blank line between blocks, one trailing
/// newline; an empty page is the empty string.
#[must_use]
pub fn assemble_page(blocks: Vec<Option<String>>) -> String {
    let blocks: Vec<String> = blocks.into_iter().flatten().collect();
    if blocks.is_empty() {
        String::new()
    } else {
        let mut page = blocks.join("\n\n");
        page.push('\n');
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::plan::plan_page;
    use ocrx_inference_api::{CapabilityProfile, PageMode, RegionTaskSpec};
    use ocrx_layout::postprocess::Region;

    fn quad(x: f64, y: f64, w: f64, h: f64) -> [[f64; 2]; 4] {
        [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
    }

    fn profile() -> CapabilityProfile {
        CapabilityProfile {
            page_mode: PageMode::RegionNative,
            region_tasks: vec![
                RegionTaskSpec {
                    kind: RegionKind::Text,
                    prompt: "ocr".to_owned(),
                    max_output_tokens: 64,
                },
                RegionTaskSpec {
                    kind: RegionKind::Table,
                    prompt: "table".to_owned(),
                    max_output_tokens: 64,
                },
                RegionTaskSpec {
                    kind: RegionKind::Formula,
                    prompt: "formula".to_owned(),
                    max_output_tokens: 64,
                },
            ],
            ..CapabilityProfile::default()
        }
    }

    fn tasks(classes: &[(usize, f64)]) -> Vec<RegionTask> {
        let regions: Vec<Region> = classes
            .iter()
            .map(|&(class_id, y)| Region {
                candidate: 0,
                class_id,
                score: 0.9,
                quad: quad(10.0, y, 200.0, 40.0),
                rank: 0,
            })
            .collect();
        plan_page(
            &regions,
            &[],
            &profile(),
            &LabelPolicy::default(),
            1000,
            1000,
            crate::pipeline::plan::CropRule::default(),
        )
        .tasks
    }

    #[test]
    fn delimiter_normalization_follows_the_official_rules() {
        assert_eq!(
            normalize_delimiters("plain $x$ text", false),
            "plain $x$ text"
        );
        assert_eq!(
            normalize_delimiters(r"value \(a+b\) here", false),
            "value  $ a+b $ here"
        );
        assert_eq!(
            normalize_delimiters(r"eq \[x^2\] end", false),
            "eq  $$ x^2 $$  end"
        );
        assert_eq!(normalize_delimiters(r"\[ x \]", false), " $$  x  $$ ");
        assert_eq!(normalize_delimiters(r"\[ x \]", true), "   x   ");
        assert_eq!(normalize_delimiters(r"only \(open", false), r"only \(open");
        // Stray dollars go before the delimiters are rewritten.
        assert_eq!(normalize_delimiters(r"\(a\) $b$", false), " $ a $ b");
    }

    #[test]
    fn formula_blocks_lose_their_delimiters() {
        assert_eq!(formula_block(r"\[ x^2 + y^2 \]"), "$$\nx^2 + y^2\n$$");
        assert_eq!(formula_block("$$\\frac{1}{2}$$"), "$$\n\\frac{1}{2}\n$$");
        assert_eq!(formula_block("  E = mc^2  "), "$$\nE = mc^2\n$$");
        // An unpaired leading or trailing delimiter comes off as well.
        assert_eq!(formula_block("$$ x"), "$$\nx\n$$");
        assert_eq!(formula_block("x \\]"), "$$\nx\n$$");
        // Two formulas in one region keep the inner delimiters.
        assert_eq!(formula_block("$$ a $$ b $$ c $$"), "$$\na $$ b $$ c\n$$");
    }

    #[test]
    fn text_titles_and_tables_assemble_per_label() {
        let policy = LabelPolicy::default();
        let tasks = tasks(&[
            (22, 0.0),
            (6, 50.0),
            (17, 100.0),
            (4, 150.0),
            (23, 200.0),
            (21, 300.0),
            (5, 400.0),
            (22, 500.0),
        ]);
        let outputs = [
            "first para\nsecond line",
            "Intro-\nduction",
            "Methods",
            "line one\nline two",
            "vert-\nical",
            "<fcel>a<fcel>b<nl><fcel>1<fcel>2<nl>",
            r"\[ \alpha + \beta \]",
            "   ",
        ];
        let blocks: Vec<Option<String>> = tasks
            .iter()
            .zip(outputs)
            .map(|(task, raw)| block_markdown(task, raw, &policy))
            .collect();
        assert_eq!(
            blocks[0].as_deref(),
            Some("first para\nsecond line"),
            "plain text keeps its line breaks"
        );
        assert_eq!(blocks[1].as_deref(), Some("# Introduction"), "doc title");
        assert_eq!(blocks[2].as_deref(), Some("## Methods"), "paragraph title");
        assert_eq!(
            blocks[3].as_deref(),
            Some("line one \nline two"),
            "content keeps breaks with a space"
        );
        assert_eq!(
            blocks[4].as_deref(),
            Some("vertical"),
            "vertical text collapses"
        );
        assert_eq!(
            blocks[5].as_deref(),
            Some("<table><tr><td>a</td><td>b</td></tr><tr><td>1</td><td>2</td></tr></table>"),
            "OTSL becomes HTML"
        );
        assert_eq!(
            blocks[6].as_deref(),
            Some("$$\n\\alpha + \\beta\n$$"),
            "display formula"
        );
        assert_eq!(blocks[7], None, "blank output is dropped");
        assert_eq!(
            assemble_page(blocks),
            "first para\nsecond line\n\n# Introduction\n\n## Methods\n\nline one \nline two\n\nvertical\n\n\
             <table><tr><td>a</td><td>b</td></tr><tr><td>1</td><td>2</td></tr></table>\n\n$$\n\\alpha + \\beta\n$$\n"
        );
    }

    #[test]
    fn empty_pages_and_degenerate_outputs() {
        assert_eq!(assemble_page(Vec::new()), "");
        assert_eq!(assemble_page(vec![None, None]), "");
        let policy = LabelPolicy::default();
        // A table whose conversion is empty is dropped.
        let table = &tasks(&[(21, 0.0)])[0];
        assert_eq!(block_markdown(table, "<nl>", &policy), None);
        // A blank formula is dropped too: an empty crop is a false-positive
        // box, never an empty formula (the simulation's rule, every kind).
        let formula = &tasks(&[(5, 0.0)])[0];
        assert_eq!(block_markdown(formula, "", &policy), None);
        assert_eq!(block_markdown(formula, "  \n ", &policy), None);
    }

    #[test]
    fn repetition_is_truncated_before_normalization() {
        let policy = LabelPolicy::default();
        let text = &tasks(&[(22, 0.0)])[0];
        assert_eq!(
            block_markdown(text, &"ab".repeat(30), &policy).as_deref(),
            Some("ab")
        );
        // Tables need 5000 characters before the rule applies.
        let table = &tasks(&[(21, 0.0)])[0];
        let raw = "<fcel>x<nl>".to_owned() + &"<ecel><nl>".repeat(2000);
        assert!(raw.chars().count() > 5000);
        let html = block_markdown(table, &raw, &policy).expect("a table");
        assert!(html.contains("<td>x</td>"), "{html}");
    }
}
