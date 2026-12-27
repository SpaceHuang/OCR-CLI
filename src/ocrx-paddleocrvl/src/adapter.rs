//! PaddleOCR-VL protocol adapter: the only module of this crate in the
//! target architecture. It owns how a generic task enters the PaddleOCR-VL
//! protocol and how a backend output decodes back — nothing else.
//!
//! Protocol shape: the prompt bytes carry the `User: …\nAssistant:\n`
//! scaffolding the model was trained against (the bare task tag alone drops
//! content; spike 2026-12-08). Two image placements exist:
//!
//! * `BeforePrompt` — the prompt has no image marker and the runtime puts
//!   the image first: `<image>User: OCR:\nAssistant:\n`. The whole-page path
//!   still uses it; changing that is a default-path decision of its own.
//! * `InPrompt` — the model's own chat template: [`chat_template_prompt`]
//!   renders `<|begin_of_sentence|>User: <__media__>{task}\nAssistant:\n`
//!   and the image goes at the marker. On table crops this is 0.13 TEDS
//!   better than image-first and reproduces the upstream engine byte for
//!   byte (R0/E2 and E3, 2026-12-27).
//!
//! The decode side is a direct transcription channel — newline normalization
//! only, no `<think>` stripping (no reasoning channel in this protocol).
//! Task-tag routing (`Table Recognition:` cell tokens etc.) is scan
//! business and never appears here.

use ocrx_inference_api::{
    AdapterId, AdapterIdentity, BackendOutput, CapabilityProfile, EncodedTask, FinishReason,
    IMAGE_MARKER, ImageBudget, ImagePlacement, InferenceError, NativeFinishReason, ProtocolAdapter,
    TaskRequest, TaskResponse,
};

/// Adapter identity (frozen display pair; mirrors the ovisocr2/3 family).
pub const PADDLE_VL_ADAPTER_ID: &str = "paddleocr-vl";
pub const PADDLE_VL_ADAPTER_VERSION: &str = "0.1.0";

/// The image token budget the model's projector metadata declares: mmproj
/// `clip.vision.image_min_pixels` 112,896 and `clip.vision.image_max_pixels`
/// 1,003,520 over the patch area 28 × 28 = 784. The pinned runtime reads the
/// pixel limits itself and ignores custom token limits for this projector
/// (R0/E0), so stating the range explicitly decodes exactly as before — and
/// keeps doing so if a runtime upgrade starts honoring the limits.
pub const IMAGE_BUDGET: ImageBudget = ImageBudget::Range {
    min_tokens: 144,
    max_tokens: 1280,
};

/// The model's chat template around a task tag, image included:
/// `<|begin_of_sentence|>User: <__media__>{tag}\nAssistant:\n`.
///
/// mtmd wraps the image chunk in `<|IMAGE_START|>`/`<|IMAGE_END|>` itself
/// for this projector, and the tokenizer adds no BOS (`add_bos_token` is 0),
/// so the template's BOS is spelled out here and the image wrapper is not.
#[must_use]
pub fn chat_template_prompt(tag: &str) -> String {
    format!("<|begin_of_sentence|>User: {IMAGE_MARKER}{tag}\nAssistant:\n")
}

/// PaddleOCR-VL protocol adapter: an in-prompt task's prompt is consumed
/// verbatim, anything else gets the image in front (the backend inserts the
/// runtime-native MTMD marker); decode normalizes newlines and passes the
/// transcription through.
#[derive(Debug, Clone)]
pub struct PaddleVLProtocolAdapter {
    identity: AdapterIdentity,
}

impl Default for PaddleVLProtocolAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl PaddleVLProtocolAdapter {
    /// Builds the adapter with the frozen identity.
    ///
    /// # Panics
    ///
    /// Never: the frozen adapter id is a compile-time constant validated by
    /// tests.
    #[must_use]
    pub fn new() -> Self {
        Self {
            identity: AdapterIdentity {
                adapter: AdapterId::new(PADDLE_VL_ADAPTER_ID).expect("frozen adapter id is valid"),
                version: PADDLE_VL_ADAPTER_VERSION.to_owned(),
            },
        }
    }
}

impl ProtocolAdapter for PaddleVLProtocolAdapter {
    fn identity(&self) -> &AdapterIdentity {
        &self.identity
    }

    /// Encodes one validated task. The protocol carries exactly one image;
    /// the prompt passes through byte-identically and its content says where
    /// the image goes — a prompt carrying one [`IMAGE_MARKER`] is an in-prompt
    /// task (the chat template), any other prompt gets the image in front.
    ///
    /// # Panics
    ///
    /// Never: validation returns errors instead.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::InvalidTask`] for a multi-image request or a
    /// prompt carrying more than one image marker.
    fn encode(&self, request: TaskRequest) -> Result<EncodedTask, InferenceError> {
        if request.images.len() != 1 {
            return Err(InferenceError::InvalidTask(format!(
                "paddleocr-vl protocol carries exactly one image per task, got {}",
                request.images.len()
            )));
        }
        let markers = request.prompt.matches(IMAGE_MARKER).count();
        let image_placement = match markers {
            0 => ImagePlacement::BeforePrompt,
            1 => ImagePlacement::InPrompt,
            _ => {
                return Err(InferenceError::InvalidTask(format!(
                    "paddleocr-vl protocol carries exactly one image marker per task, got {markers}"
                )));
            }
        };
        Ok(EncodedTask {
            prompt: request.prompt,
            images: request.images,
            image_placement,
            generation: request.generation,
            image_tokens_override: request.image_tokens_override,
            retry_sampling: request.retry_sampling,
            repetition_guard: request.repetition_guard,
        })
    }

    /// The capability profile the model declares (region tasks, table wire
    /// format, the projector's own 144–1280 token range
    /// ([`IMAGE_BUDGET`])).
    fn capability(&self) -> CapabilityProfile {
        crate::capability::capability()
    }

    /// Decodes one backend output: normalize newlines → dual-text response
    /// (the protocol has no reasoning channel, so `text` and `raw_text` are
    /// the same normalized transcription) with the decode echo passed
    /// through untouched.
    ///
    /// # Panics
    ///
    /// Never: normalization is total over any input.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::AdapterDecode`] for a finish reason the
    /// protocol cannot interpret.
    fn decode(&self, output: BackendOutput) -> Result<TaskResponse, InferenceError> {
        let normalized_raw = normalize_line_endings(&output.text);
        Ok(TaskResponse {
            // The transcription IS the payload: no strip step exists, so the
            // clean and raw sides carry the same normalized bytes.
            text: normalized_raw.clone(),
            raw_text: normalized_raw,
            finish_reason: finish_reason(output.native_finish_reason)?,
            usage: output.usage,
            think_blocks_stripped: 0,
            // RBLK-1: the echo comes from the backend output, never from a
            // request copy and never defaulted.
            decode_echo: output.decode_echo,
            warnings: Vec::new(),
        })
    }
}

/// Maps the native finish reason onto the generic set (PaddleOCR-VL
/// protocol: 1:1).
fn finish_reason(native: NativeFinishReason) -> Result<FinishReason, InferenceError> {
    Ok(match native {
        NativeFinishReason::Eos => FinishReason::Eos,
        NativeFinishReason::StopToken => FinishReason::StopToken,
        NativeFinishReason::MaxTokens => FinishReason::MaxTokens,
        NativeFinishReason::Invalid => FinishReason::Invalid,
        NativeFinishReason::RepetitionLoop => FinishReason::RepetitionLoop,
    })
}

/// Newline normalization (`\r\n` and stray `\r` fold to `\n`); the raw
/// sidecar is this normalization result.
pub(crate) fn normalize_line_endings(input: &str) -> String {
    input.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocrx_inference_api::{DecodeEcho, GenerationParams, ImageInput, RetrySampling, TokenUsage};

    fn adapter() -> PaddleVLProtocolAdapter {
        PaddleVLProtocolAdapter::new()
    }

    fn request(prompt: &str) -> TaskRequest {
        TaskRequest::new(
            prompt,
            vec![ImageInput::new("img", 1, 1, vec![1, 2, 3]).unwrap()],
            GenerationParams {
                max_output_tokens: 1024,
                temperature_milli: 0,
                thinking: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn identity_is_the_frozen_display_pair() {
        let adapter = adapter();
        assert_eq!(adapter.identity().adapter.as_str(), "paddleocr-vl");
        assert_eq!(adapter.identity().version, "0.1.0");
    }

    #[test]
    fn encode_places_the_image_before_an_untouched_prompt() {
        let adapter = adapter();
        // The frozen pack bytes pass through unchanged (scaffolding kept,
        // no marker rewriting at the protocol layer).
        let frozen_prompt = "User: OCR:\nAssistant:\n";
        let encoded = adapter.encode(request(frozen_prompt)).unwrap();
        assert_eq!(encoded.prompt, frozen_prompt);
        assert_eq!(encoded.image_placement, ImagePlacement::BeforePrompt);
        assert_eq!(encoded.images.len(), 1);
        assert_eq!(encoded.generation.max_output_tokens, 1024);
        assert_eq!(encoded.generation.temperature_milli, 0);
        assert!(!encoded.generation.thinking);
        // Retry variants ride along untouched.
        let mut retry = request("p");
        retry.image_tokens_override = Some(2048);
        retry.retry_sampling = Some(RetrySampling::new(1_200, 64).unwrap());
        let encoded = adapter.encode(retry).unwrap();
        assert_eq!(encoded.image_tokens_override, Some(2048));
        assert!(encoded.retry_sampling.is_some());
    }

    #[test]
    fn encode_declares_in_prompt_placement_for_a_template_prompt() {
        // The chat template carries the marker after "User: ": the task is
        // in-prompt and the prompt still passes through byte-identically.
        let adapter = adapter();
        let template = chat_template_prompt("Table Recognition:");
        assert_eq!(
            template,
            "<|begin_of_sentence|>User: <__media__>Table Recognition:\nAssistant:\n"
        );
        let encoded = adapter.encode(request(&template)).unwrap();
        assert_eq!(encoded.prompt, template);
        assert_eq!(encoded.image_placement, ImagePlacement::InPrompt);
        assert_eq!(encoded.images.len(), 1);
        // More than one marker is not a task this protocol can encode.
        let doubled = request(&format!("{IMAGE_MARKER}{IMAGE_MARKER}p"));
        assert!(matches!(
            adapter.encode(doubled),
            Err(InferenceError::InvalidTask(_))
        ));
    }

    #[test]
    fn capability_carries_the_range_the_projector_metadata_declares() {
        // mmproj: image_min_pixels 112,896 / image_max_pixels 1,003,520 over
        // the 28 x 28 patch area.
        assert_eq!(112_896 / 784, 144);
        assert_eq!(1_003_520 / 784, 1280);
        assert_eq!(
            adapter().capability().image_budget,
            Some(ImageBudget::Range {
                min_tokens: 144,
                max_tokens: 1280
            })
        );
        assert_eq!(IMAGE_BUDGET.max_tokens(), 1280);
    }

    #[test]
    fn encode_rejects_multi_image_requests() {
        let mut multi = request("p");
        multi
            .images
            .push(ImageInput::new("img2", 1, 1, vec![4, 5, 6]).unwrap());
        assert!(matches!(
            adapter().encode(multi),
            Err(InferenceError::InvalidTask(_))
        ));
    }

    #[test]
    fn decode_is_a_direct_transcription_channel() {
        // No reasoning channel: `<think>`-looking content is model output
        // and must survive untouched (differs from the Ovis family).
        let adapter = adapter();
        let output = BackendOutput {
            text: "title\nbody <think>leak</think> tail".to_owned(),
            native_finish_reason: NativeFinishReason::Eos,
            usage: TokenUsage::default(),
            decode_echo: DecodeEcho::default(),
        };
        let response = adapter.decode(output).unwrap();
        assert_eq!(response.text, "title\nbody <think>leak</think> tail");
        assert_eq!(response.raw_text, response.text);
        assert_eq!(response.think_blocks_stripped, 0);
        assert!(response.warnings.is_empty());
        assert_eq!(response.finish_reason, FinishReason::Eos);
    }

    #[test]
    fn decode_normalizes_line_endings_on_both_sides() {
        let adapter = adapter();
        let output = BackendOutput {
            text: "a\r\nb\rc".to_owned(),
            native_finish_reason: NativeFinishReason::MaxTokens,
            usage: TokenUsage::default(),
            decode_echo: DecodeEcho::default(),
        };
        let response = adapter.decode(output).unwrap();
        assert_eq!(response.text, "a\nb\nc");
        assert_eq!(response.raw_text, "a\nb\nc");
        assert_eq!(response.finish_reason, FinishReason::MaxTokens);
    }

    #[test]
    fn decode_passes_the_backend_echo_and_usage_through_untouched() {
        let adapter = adapter();
        let echo = DecodeEcho {
            image_tokens: Some(2048),
            sampling: Some(RetrySampling::new(1_200, 64).unwrap()),
        };
        let output = BackendOutput {
            text: "raw".to_owned(),
            native_finish_reason: NativeFinishReason::RepetitionLoop,
            usage: TokenUsage {
                input_tokens: Some(9),
                output_tokens: 4,
            },
            decode_echo: echo,
        };
        let response = adapter.decode(output).unwrap();
        // The receipt equals the backend value even though a request copy
        // would have been None — proving the RBLK-1 channel direction.
        assert_eq!(response.decode_echo, echo);
        assert_eq!(response.finish_reason, FinishReason::RepetitionLoop);
        assert_eq!(
            response.usage,
            TokenUsage {
                input_tokens: Some(9),
                output_tokens: 4,
            }
        );
    }
}
