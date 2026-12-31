//! Port of PaddleX's `convert_otsl_to_html` and of the helpers it is built
//! from (`otsl_pad_to_sqr_v2`, `otsl_extract_tokens_and_text`,
//! `otsl_parse_texts`, `export_to_html`), translated from
//! `paddlex/inference/pipelines/paddleocr_vl/utils.py` at commit `2528f22` of
//! <https://github.com/PaddlePaddle/PaddleX>.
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
//! * An empty data cell (`<fcel>` followed by another tag) yields an empty
//!   cell. Upstream reads the item after a `<fcel>` without a check, so it
//!   copies the next tag into the cell text: `<fcel><nl>` renders as
//!   `&lt;nl&gt;`. No such cell occurs in the 768 table outputs of the
//!   OmniDocBench run this port was validated against.
//! * Cells are always `<td>`. Upstream emits `<th>` when a cell is flagged
//!   as a column header, but nothing in this conversion sets that flag.
//! * Whitespace trimming uses Rust `str::trim` (the Unicode `White_Space`
//!   property) where upstream uses Python `str.strip`; the two differ only on
//!   U+001C–U+001F and U+180E.
//!
//! Everything else is upstream behaviour, including its rough edges: a
//! `<lcel>` after an empty data cell does not widen that cell, and a cell
//! whose spans overlap a later cell loses the overlapped slots to it.

const NL: &str = "<nl>";
const FCEL: &str = "<fcel>";
const ECEL: &str = "<ecel>";
const LCEL: &str = "<lcel>";
const UCEL: &str = "<ucel>";
const XCEL: &str = "<xcel>";
const TAGS: [&str; 6] = [NL, FCEL, ECEL, LCEL, UCEL, XCEL];

/// Converts an OTSL table-structure string into HTML, as PaddleX's
/// `convert_otsl_to_html` does.
///
/// Rows are padded or truncated to a common width first; a cell followed by
/// `<lcel>`/`<xcel>` or covered from below by `<ucel>`/`<xcel>` gets the
/// matching `colspan`/`rowspan`. Returns an empty string when the input holds
/// no table cell. The result is compact (`<table><tr>…</tr></table>`); the
/// Markdown fences the page pipeline wraps it in are the caller's job.
///
/// # Panics
///
/// Never: every lookup is bounds-checked.
#[must_use]
pub fn otsl_to_html(raw: &str) -> String {
    let padded = pad_to_sqr_v2(raw);
    let (tokens, texts) = extract_tokens_and_text(&padded);
    let (cells, rows) = parse_texts(&texts, &tokens);
    export_to_html(&cells, &rows)
}

/// Pads or truncates every row to the width that minimises the total
/// deviation from the row lengths (upstream `otsl_pad_to_sqr_v2`).
///
/// The search never goes below the last data cell of any row, so a data cell
/// is never cut; only trailing non-data cells are.
fn pad_to_sqr_v2(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.contains(NL) {
        return format!("{raw}{NL}");
    }
    // Per row: the cells, how many there are, and the index after the last
    // data cell.
    let mut row_data: Vec<(Vec<&str>, usize, usize)> = Vec::new();
    for line in raw.split(NL) {
        if line.is_empty() {
            continue;
        }
        let cells = find_cells(line);
        if cells.is_empty() {
            continue;
        }
        let total = cells.len();
        let min_len = cells
            .iter()
            .rposition(|cell| cell.starts_with(FCEL))
            .map_or(0, |i| i + 1);
        row_data.push((cells, total, min_len));
    }
    if row_data.is_empty() {
        return String::from(NL);
    }

    let search_start = row_data.iter().map(|row| row.2).max().unwrap_or(0);
    let search_end = search_start.max(row_data.iter().map(|row| row.1).max().unwrap_or(0));
    let mut min_total_cost = usize::MAX;
    let mut optimal_width = search_end;
    for width in search_start..=search_end {
        let cost = row_data
            .iter()
            .map(|row| row.1.abs_diff(width))
            .sum::<usize>();
        if cost < min_total_cost {
            min_total_cost = cost;
            optimal_width = width;
        }
    }

    let mut out = String::new();
    for (i, (cells, total, _)) in row_data.iter().enumerate() {
        if i > 0 {
            out.push_str(NL);
        }
        for cell in cells.iter().take(optimal_width) {
            out.push_str(cell);
        }
        for _ in *total..optimal_width {
            out.push_str(ECEL);
        }
    }
    out.push_str(NL);
    out
}

/// Splits one row into its cells: each cell starts at a tag and runs up to
/// the next tag. This is upstream's `OTSL_FIND_PATTERN`
/// (`(?:tag).*?(?=tag|$)` with `DOTALL`) applied with `findall`.
///
/// Text before the first tag is not part of any cell and is dropped. Python's
/// `$` also matches just before a single newline that ends the row, so that
/// newline stays outside the last cell.
fn find_cells(line: &str) -> Vec<&str> {
    let mut cells = Vec::new();
    let mut at = 0;
    while let Some((start, _)) = find_tag(line, at) {
        let end = find_tag(line, start + 1).map_or(
            line.len() - usize::from(line.ends_with('\n')),
            |(next, _)| next,
        );
        cells.push(&line[start..end]);
        at = end;
    }
    cells
}

/// Splits the padded string into its tag sequence and into the interleaved
/// list of tags and non-blank text parts (upstream
/// `otsl_extract_tokens_and_text`).
fn extract_tokens_and_text(s: &str) -> (Vec<&'static str>, Vec<&str>) {
    let mut tokens = Vec::new();
    let mut texts = Vec::new();
    let mut at = 0;
    while let Some((start, tag)) = find_tag(s, at) {
        push_text(&mut texts, &s[at..start]);
        tokens.push(tag);
        texts.push(tag);
        at = start + tag.len();
    }
    push_text(&mut texts, &s[at..]);
    (tokens, texts)
}

/// Byte offset and tag of the first OTSL tag in `s` at or after `from`.
fn find_tag(s: &str, from: usize) -> Option<(usize, &'static str)> {
    let mut at = from;
    while let Some(rel) = s[at..].find('<') {
        let start = at + rel;
        if let Some(tag) = TAGS.iter().copied().find(|tag| s[start..].starts_with(tag)) {
            return Some((start, tag));
        }
        at = start + 1;
    }
    None
}

/// Appends a text part unless it is blank.
fn push_text<'a>(texts: &mut Vec<&'a str>, part: &'a str) {
    if !part.trim().is_empty() {
        texts.push(part);
    }
}

fn is_tag(s: &str) -> bool {
    TAGS.contains(&s)
}

/// `<fcel>`, `<ecel>`, `<lcel>`, `<ucel>` or `<xcel>`: a tag that occupies a
/// column, as opposed to the `<nl>` that closes the row.
fn is_cell_tag(s: &str) -> bool {
    s != NL && is_tag(s)
}

/// One table cell: its text, its spans, and the grid position of its
/// top-left corner.
struct Cell<'a> {
    text: &'a str,
    row_span: usize,
    col_span: usize,
    row: usize,
    col: usize,
}

/// Groups the tags into rows and derives each cell's text and spans (upstream
/// `otsl_parse_texts`). Returns the cells and the row-by-tag matrix.
fn parse_texts<'a>(
    texts: &[&'a str],
    tokens: &[&'static str],
) -> (Vec<Cell<'a>>, Vec<Vec<&'static str>>) {
    let mut rows: Vec<Vec<&'static str>> = Vec::new();
    let mut current: Vec<&'static str> = Vec::new();
    for token in tokens {
        if *token == NL {
            if !current.is_empty() {
                rows.push(std::mem::take(&mut current));
            }
        } else {
            current.push(*token);
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }

    // Matrix completeness: every row gets the widest row's column count, and
    // the texts are replayed over that matrix row by row, so each data cell
    // is followed by its own text and each row by a `<nl>`.
    let mut texts: Vec<&'a str> = texts.to_vec();
    if !rows.is_empty() {
        let max_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        for row in &mut rows {
            row.resize(max_cols, ECEL);
        }
        let mut new_texts: Vec<&'a str> = Vec::new();
        let mut text_idx = 0;
        for row in &rows {
            for token in row {
                new_texts.push(token);
                if text_idx < texts.len() && texts[text_idx] == *token {
                    text_idx += 1;
                    if text_idx < texts.len() && !is_tag(texts[text_idx]) {
                        new_texts.push(texts[text_idx]);
                        text_idx += 1;
                    }
                }
            }
            new_texts.push(NL);
            if text_idx < texts.len() && texts[text_idx] == NL {
                text_idx += 1;
            }
        }
        texts = new_texts;
    }

    let mut cells = Vec::new();
    let (mut r_idx, mut c_idx) = (0, 0);
    for (i, text) in texts.iter().enumerate() {
        if *text == FCEL || *text == ECEL {
            let (mut row_span, mut col_span) = (1, 1);
            let mut cell_text: &'a str = "";
            let mut right_offset: usize = 1;
            if *text != ECEL {
                // A data cell's text is the item right after it, when that
                // item is not a tag (see "Differences from upstream").
                if let Some(next) = texts.get(i + 1) {
                    if !is_tag(next) {
                        cell_text = next;
                    }
                }
                right_offset = 2;
            }
            let next_right_cell = texts.get(i + right_offset).copied().unwrap_or("");
            let next_bottom_cell = rows
                .get(r_idx + 1)
                .and_then(|row| row.get(c_idx))
                .copied()
                .unwrap_or("");
            if next_right_cell == LCEL || next_right_cell == XCEL {
                col_span += count_right(&rows, c_idx + 1, r_idx);
            }
            if next_bottom_cell == UCEL || next_bottom_cell == XCEL {
                row_span += count_down(&rows, c_idx, r_idx + 1);
            }
            cells.push(Cell {
                text: cell_text,
                row_span,
                col_span,
                row: r_idx,
                col: c_idx,
            });
        }
        // Text parts sit between the tags and move neither index.
        if is_cell_tag(text) {
            c_idx += 1;
        }
        if *text == NL {
            r_idx += 1;
            c_idx = 0;
        }
    }
    (cells, rows)
}

/// Number of consecutive `<lcel>`/`<xcel>` in row `r_idx`, from column
/// `c_idx` on (upstream `count_right`).
fn count_right(rows: &[Vec<&'static str>], c_idx: usize, r_idx: usize) -> usize {
    rows.get(r_idx).map_or(0, |row| {
        row.iter()
            .skip(c_idx)
            .take_while(|tag| **tag == LCEL || **tag == XCEL)
            .count()
    })
}

/// Number of consecutive `<ucel>`/`<xcel>` in column `c_idx`, from row
/// `r_idx` down (upstream `count_down`).
fn count_down(rows: &[Vec<&'static str>], c_idx: usize, r_idx: usize) -> usize {
    let mut span = 0;
    for row in rows.iter().skip(r_idx) {
        match row.get(c_idx) {
            Some(&tag) if tag == UCEL || tag == XCEL => span += 1,
            _ => break,
        }
    }
    span
}

/// Renders the cells on a grid of the matrix's dimensions (upstream
/// `export_to_html`). A cell is written at its top-left corner only; a slot
/// no cell covers is written as an empty cell.
fn export_to_html(cells: &[Cell<'_>], rows: &[Vec<&'static str>]) -> String {
    let nrows = rows.len();
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cells.is_empty() {
        return String::new();
    }
    // The cell covering each slot, in the order the cells were parsed, so a
    // later cell overwrites an earlier one exactly as upstream's grid does.
    let mut grid: Vec<Option<&Cell<'_>>> = vec![None; nrows * ncols];
    for cell in cells {
        for i in cell.row.min(nrows)..(cell.row + cell.row_span).min(nrows) {
            for j in cell.col.min(ncols)..(cell.col + cell.col_span).min(ncols) {
                grid[i * ncols + j] = Some(cell);
            }
        }
    }

    let mut body = String::new();
    for i in 0..nrows {
        body.push_str("<tr>");
        for j in 0..ncols {
            match grid[i * ncols + j] {
                None => body.push_str("<td></td>"),
                Some(cell) if cell.row == i && cell.col == j => {
                    body.push_str("<td");
                    if cell.row_span > 1 {
                        body.push_str(&format!(" rowspan=\"{}\"", cell.row_span));
                    }
                    if cell.col_span > 1 {
                        body.push_str(&format!(" colspan=\"{}\"", cell.col_span));
                    }
                    body.push('>');
                    body.push_str(&escape_html(cell.text.trim()));
                    body.push_str("</td>");
                }
                Some(_) => {}
            }
        }
        body.push_str("</tr>");
    }
    format!("<table>{body}</table>")
}

/// Escapes text for HTML as Python's `html.escape(text, quote=True)` does.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_rows_and_cells() {
        let raw = "<fcel>A<fcel>B<nl><fcel>C<fcel>D<nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td>D</td></tr></table>"
        );
    }

    #[test]
    fn vertical_and_horizontal_continuations_become_spans() {
        let raw = "<fcel>A<fcel>B<nl><ucel><fcel>C<nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td rowspan=\"2\">A</td><td>B</td></tr><tr><td>C</td></tr></table>"
        );
        let raw = "<fcel>A<lcel><fcel>B<nl><ecel><ecel><ecel><nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table>\
                <tr><td colspan=\"2\">A</td><td>B</td></tr>\
                <tr><td></td><td></td><td></td></tr>\
             </table>"
        );
    }

    #[test]
    fn xcel_spans_both_ways() {
        let raw = "<fcel>A<xcel><nl><xcel><fcel>D<nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td rowspan=\"2\" colspan=\"2\">A</td></tr><tr><td>D</td></tr></table>"
        );
    }

    #[test]
    fn short_rows_are_padded_with_empty_cells() {
        let raw = "<fcel>A<fcel>B<nl><fcel>C<nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td></td></tr></table>"
        );
    }

    #[test]
    fn long_rows_are_truncated_but_never_past_a_data_cell() {
        // All widths cost the same, so the smallest one wins and the second
        // row loses its trailing empty cells.
        let raw = "<fcel>A<nl><fcel>B<ecel><ecel><ecel><nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td>A</td></tr><tr><td>B</td></tr></table>"
        );
    }

    #[test]
    fn input_without_a_row_break_still_makes_one_row() {
        assert_eq!(
            otsl_to_html("<fcel>A"),
            "<table><tr><td>A</td></tr></table>"
        );
    }

    #[test]
    fn input_without_a_table_cell_yields_nothing() {
        assert_eq!(otsl_to_html(""), "");
        assert_eq!(otsl_to_html("  \n "), "");
        assert_eq!(otsl_to_html("plain prose only"), "");
        assert_eq!(otsl_to_html("<nl><nl>"), "");
    }

    #[test]
    fn text_outside_cells_is_dropped_and_cell_text_is_trimmed() {
        assert_eq!(
            otsl_to_html("garbage<fcel>  A  <nl>trailing"),
            "<table><tr><td>A</td></tr></table>"
        );
    }

    #[test]
    fn cell_text_is_escaped_like_html_escape() {
        let raw = "<fcel>a & b <c> \"d\" 'e'<nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table><tr><td>a &amp; b &lt;c&gt; &quot;d&quot; &#x27;e&#x27;</td></tr></table>"
        );
    }

    #[test]
    fn line_breaks_inside_a_cell_are_kept_but_one_ending_the_row_is_not() {
        assert_eq!(
            otsl_to_html("<fcel>a\nb<nl>"),
            "<table><tr><td>a\nb</td></tr></table>"
        );
        assert_eq!(
            otsl_to_html("<fcel>a\n<nl>"),
            "<table><tr><td>a</td></tr></table>"
        );
    }

    #[test]
    fn empty_data_cells_yield_empty_cells() {
        assert_eq!(
            otsl_to_html("<fcel><nl>"),
            "<table><tr><td></td></tr></table>"
        );
        assert_eq!(
            otsl_to_html("<fcel>A<nl><fcel>"),
            "<table><tr><td>A</td></tr><tr><td></td></tr></table>"
        );
    }

    #[test]
    fn empty_cells_keep_their_place_in_the_grid() {
        let raw = "<fcel>A<ecel><fcel>B<nl><ecel><fcel>C<ecel><nl>";
        assert_eq!(
            otsl_to_html(raw),
            "<table>\
                <tr><td>A</td><td></td><td>B</td></tr>\
                <tr><td></td><td>C</td><td></td></tr>\
             </table>"
        );
    }

    #[test]
    fn pads_and_finds_cells_like_upstream() {
        assert_eq!(
            pad_to_sqr_v2("  <fcel>A<fcel>B<nl><fcel>C  "),
            "<fcel>A<fcel>B<nl><fcel>C<ecel><nl>"
        );
        assert_eq!(pad_to_sqr_v2("no tags here"), "no tags here<nl>");
        assert_eq!(find_cells("<fcel>a x<fcel>b\n"), ["<fcel>a x", "<fcel>b"]);
        assert_eq!(
            find_cells("lead <ecel><lcel>tail"),
            ["<ecel>", "<lcel>tail"]
        );
    }
}
