//! PaddleX cell-token → HTML conversion (`Table Recognition:` output
//! format). The table-structure token vocabulary is the SLANet family:
//! `<fcel>` opens a data cell, `<ecel>` an empty cell, `<lcel>` a
//! left-span continuation, `<nl>` ends the row. Rendering follows the
//! PaddleX convention: consecutive `<lcel>` after a data cell widen its
//! `colspan`; an `<ecel>` emits an empty `<td>`; cell text is HTML-escaped.
//!
//! This is the renderer of the whole-page table-routing path, moved here
//! unchanged from `ocrx_paddleocrvl::html`. It predates the port of PaddleX's
//! own converter ([`super::otsl_to_html`](crate::otsl_to_html)): it does not
//! pad short rows, ignores `<ucel>`/`<xcel>`, and escapes `&`, `<`, `>` and
//! `"` but not `'`. Its output is part of the default scan path's
//! byte-identity contract, so it stays frozen; the region-native page
//! pipeline uses [`crate::otsl_to_html`] instead.

/// One tokenized table cell.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
    /// `<fcel>` — a data cell with captured text.
    Data(String),
    /// `<ecel>` — an empty cell.
    Empty,
    /// `<lcel>` — a horizontal span continuation.
    Span,
}

/// Converts a raw `Table Recognition:` model output into `<table>` HTML.
///
/// Text outside any table token is dropped (the tag is table-scoped by
/// protocol); a row is flushed at `<nl>` and at the end of input. Returns
/// an empty string when no cell token exists at all.
///
/// # Panics
///
/// Never: the scanner is total over any input.
#[must_use]
pub fn cell_tokens_to_html(raw: &str) -> String {
    fn flush_row(current: &mut Vec<(String, u32)>, rows: &mut Vec<Vec<(String, u32)>>) {
        if !current.is_empty() {
            rows.push(std::mem::take(current));
        }
    }

    let mut rows: Vec<Vec<(String, u32)>> = Vec::new();
    let mut current: Vec<(String, u32)> = Vec::new();
    let mut has_cells = false;
    let mut rest = raw;
    let mut pending: Option<Cell> = None;

    loop {
        let Some((start, kind, end)) = next_token(rest) else {
            // Tail text after the last token belongs to a pending data cell.
            if let Some(Cell::Data(mut text)) = pending.take() {
                text.push_str(rest);
                if !text.trim().is_empty() {
                    push_data(&mut current, text);
                }
            }
            flush_row(&mut current, &mut rows);
            break;
        };
        // Text between the previous token and this one is the pending
        // cell's content.
        let between = &rest[..start];
        if let Some(cell) = pending.take() {
            match cell {
                Cell::Data(mut text) => {
                    text.push_str(between);
                    if !text.trim().is_empty() {
                        push_data(&mut current, text);
                    }
                }
                other => push_cell(&mut current, other),
            }
        }
        rest = &rest[end..];
        match kind {
            TokenKind::NewRow => {
                flush_row(&mut current, &mut rows);
                pending = None;
            }
            TokenKind::Fixed => {
                has_cells = true;
                pending = Some(Cell::Data(String::new()));
            }
            TokenKind::Empty => {
                has_cells = true;
                pending = Some(Cell::Empty);
            }
            TokenKind::Span => {
                has_cells = true;
                pending = Some(Cell::Span);
            }
        }
    }

    if !has_cells {
        return String::new();
    }
    let mut html = String::from("<table>");
    for row in &rows {
        html.push_str("<tr>");
        for (text, colspan) in row {
            if *colspan > 1 {
                html.push_str("<td colspan=\"");
                html.push_str(&colspan.to_string());
                html.push_str("\">");
            } else {
                html.push_str("<td>");
            }
            html.push_str(text);
            html.push_str("</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    html
}

#[derive(Debug, Clone, Copy)]
enum TokenKind {
    Fixed,
    Empty,
    Span,
    NewRow,
}

/// Finds the next cell-token occurrence; returns its byte offset, kind,
/// and end offset (offset + token length).
fn next_token(rest: &str) -> Option<(usize, TokenKind, usize)> {
    let mut search = 0;
    while let Some(rel) = rest[search..].find('<') {
        let start = search + rel;
        for (token, kind) in [
            ("<fcel>", TokenKind::Fixed),
            ("<ecel>", TokenKind::Empty),
            ("<lcel>", TokenKind::Span),
            ("<nl>", TokenKind::NewRow),
        ] {
            if rest[start..].starts_with(token) {
                return Some((start, kind, start + token.len()));
            }
        }
        search = start + 1;
    }
    None
}

/// Appends a data cell, HTML-escaping the text.
fn push_data(current: &mut Vec<(String, u32)>, text: String) {
    push_cell(current, Cell::Data(escape_html(&text)));
}

/// Appends a cell, folding span continuations into the previous cell's
/// colspan (a leading span with nothing to fold becomes an empty cell).
fn push_cell(current: &mut Vec<(String, u32)>, cell: Cell) {
    match cell {
        Cell::Data(text) => current.push((text, 1)),
        Cell::Empty => current.push((String::new(), 1)),
        Cell::Span => match current.last_mut() {
            Some((_, colspan)) => *colspan += 1,
            None => current.push((String::new(), 1)),
        },
    }
}

/// Escapes the HTML-sensitive characters of cell text.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_rows_and_cells_with_escaping() {
        let raw = "<fcel>年份<fcel>热狗价格<nl><fcel>2008<fcel>1 & 2<nl>";
        let html = cell_tokens_to_html(raw);
        assert_eq!(
            html,
            "<table><tr><td>年份</td><td>热狗价格</td></tr><tr><td>2008</td><td>1 &amp; 2</td></tr></table>"
        );
    }

    #[test]
    fn spans_fold_into_the_previous_cells_colspan() {
        let raw = "<fcel>价格与产量<lcel><lcel><lcel><lcel><lcel><nl><fcel>年份<ecel><nl>";
        let html = cell_tokens_to_html(raw);
        assert!(html.contains("<td colspan=\"6\">价格与产量</td>"), "{html}");
        // The second row: one data cell plus one empty cell.
        assert!(html.contains("<tr><td>年份</td><td></td></tr>"), "{html}");
    }

    #[test]
    fn empty_cells_and_span_leading_rows_render_as_empty_cells() {
        let raw = "<lcel><ecel><nl>";
        let html = cell_tokens_to_html(raw);
        assert_eq!(html, "<table><tr><td></td><td></td></tr></table>");
    }

    #[test]
    fn non_table_text_is_dropped_and_no_tokens_yields_empty() {
        assert_eq!(cell_tokens_to_html("plain prose only"), "");
        assert_eq!(cell_tokens_to_html(""), "");
        // Prose between tokens is cell content, not dropped.
        let html = cell_tokens_to_html("prose <fcel>cell");
        assert_eq!(html, "<table><tr><td>cell</td></tr></table>");
    }

    #[test]
    fn trailing_rows_without_nl_are_flushed() {
        let raw = "<fcel>a<nl><fcel>b<fcel>c";
        let html = cell_tokens_to_html(raw);
        assert_eq!(
            html,
            "<table><tr><td>a</td></tr><tr><td>b</td><td>c</td></tr></table>"
        );
    }

    #[test]
    fn stray_angle_brackets_in_cells_are_escaped() {
        let raw = "<fcel>a < b > c<nl>";
        let html = cell_tokens_to_html(raw);
        assert!(html.contains("a &lt; b &gt; c"), "{html}");
    }
}
