//! The PaddleOCR-VL prompt pack (spike 2026-12-08): the frozen bytes carry
//! the official chat-template scaffolding around the `OCR:` task tag — the
//! spike proved the scaffolding is functionally required (the bare task tag
//! alone dropped the left column of a two-column page).
//!
//! The bytes carry no image marker, so the runtime puts the image first:
//! `<image>User: OCR:\nAssistant:\n`. The spike took that for equivalent to
//! the official template ordering (`User: <image>…`); R0/E2 (2026-12-27)
//! found it 0.13 TEDS worse on table crops and equivalent on text crops.
//! The whole-page prompt stays frozen until that is decided as a
//! default-path change; the region-native pipeline uses the template
//! ordering (`ocrx_paddleocrvl::chat_template_prompt`).
//! Constants stay private; consumers read through the pack registry.

use super::PromptPack;

/// The frozen prompt: chat-template scaffolding + official task tag. The
/// runtime prepends the MTMD image marker (BeforePrompt placement), so the
/// composed input is `<image>User: OCR:\nAssistant:\n`; the vocab adds no
/// BOS (`add_bos_token` is 0), so the template's `<|begin_of_sentence|>`
/// is absent on this path.
const OCR_TAG_V1: &str = "User: OCR:\nAssistant:\n";

/// Prompt identity/version carried into checkpoint compatibility (§7.1).
const PROMPT_ID: &str = "ocr-tag";
const PROMPT_VERSION: &str = "ocr-tag-v1";
const PROMPT_SCHEMA_VERSION: u32 = 1;

/// The frozen PaddleOCR-VL pack.
pub static PACK: PromptPack = PromptPack {
    prompt: OCR_TAG_V1,
    id: PROMPT_ID,
    version: PROMPT_VERSION,
    schema_version: PROMPT_SCHEMA_VERSION,
};
