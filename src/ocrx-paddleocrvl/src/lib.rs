//! PaddleOCR-VL protocol adapter crate: only the adapter lives here.
//! Model-transport concerns (image marker placement, prompt passthrough,
//! newline normalization) stay; the OCR business parsing (markdown
//! assembly, bbox, page documents) belongs to `ocrx-scan`.
//!
//! Unlike the Ovis family, the PaddleOCR-VL protocol is a direct
//! transcription channel: the model emits content only — there is no
//! `<think>` reasoning block to strip (spike 2026-12-08: chat template has
//! no reasoning channel; outputs terminate directly at `</s>`).

pub mod adapter;
pub mod html;

pub use adapter::{IMAGE_BUDGET, chat_template_prompt};

pub const ADAPTER_ID: &str = "paddleocr-vl";
pub const MAX_OUTPUT_TOKENS: u32 = 16_384;
