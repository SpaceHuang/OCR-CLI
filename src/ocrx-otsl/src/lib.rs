//! OTSL table-structure → HTML conversion.
//!
//! OTSL is the table wire format of PaddleOCR-VL (and of the model families
//! that follow it, such as MiniCPM-OCR 1.0): `<fcel>` opens a data cell,
//! `<ecel>` is an empty cell, `<lcel>` continues a cell from the left,
//! `<ucel>` continues it from above, `<xcel>` does both, and `<nl>` ends the
//! row. Two renderers live here because two scan paths need different ones:
//!
//! * [`otsl_to_html`] — port of PaddleX's `convert_otsl_to_html`. It pads the
//!   rows to a common width first and resolves the vertical and horizontal
//!   continuations into `rowspan`/`colspan`. The region-native page pipeline
//!   uses it.
//! * [`cell_tokens_to_html`] — the renderer the whole-page table-routing path
//!   has shipped since PaddleOCR-VL support landed. It knows four of the six
//!   tags and folds `<lcel>` into the previous cell's `colspan`. Its output is
//!   frozen: the default scan path must stay byte-identical.
//!
//! The crate has no dependencies. The input is untrusted model output, and
//! neither renderer panics on any input.

pub mod legacy;
pub mod official;

pub use legacy::cell_tokens_to_html;
pub use official::otsl_to_html;
