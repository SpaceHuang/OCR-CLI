//! OTSL → HTML conversion for the `Table Recognition:` output format.
//!
//! The renderers live in `ocrx-otsl`; this module re-exports them so the
//! existing call path (`ocrx_paddleocrvl::html::cell_tokens_to_html`) keeps
//! working unchanged.
//!
//! * [`cell_tokens_to_html`] — the legacy renderer of the whole-page
//!   table-routing path (`<fcel>`, `<ecel>`, `<lcel>`, `<nl>` only). Its
//!   output is frozen.
//! * [`otsl_to_html`] — the port of PaddleX's `convert_otsl_to_html`
//!   (padded rows, `rowspan`/`colspan`), used by the region-native page
//!   pipeline.

pub use ocrx_otsl::cell_tokens_to_html;
pub use ocrx_otsl::otsl_to_html;
