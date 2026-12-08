//! The PaddleOCR-VL prompt pack (spike 2026-12-08): the frozen bytes carry
//! the official chat-template scaffolding around the `OCR:` task tag — the
//! spike proved the scaffolding is functionally required (the bare task tag
//! alone dropped the left column of a two-column page) and that the
//! runtime's marker-first composition produces quality equivalent to the
//! official template ordering (`spike/vl18-load/out/spike-report.md`).
//! Constants stay private; consumers read through the pack registry.

use super::PromptPack;

/// The frozen prompt: chat-template scaffolding + official task tag. The
/// runtime prepends the MTMD image marker (BeforePrompt placement), so the
/// composed input is `<image>User: OCR:\nAssistant:\n` with the template's
/// BOS added by the vocab.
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
