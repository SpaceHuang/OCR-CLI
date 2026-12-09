//! Table routing gate for the PaddleOCR-VL adapter (route-B layout →
//! region → task-tag routing).
//!
//! Flow per page (post-decode, same gate layer as the reread pipeline):
//! the route-B layout detector finds `table` regions on the rendered page;
//! each region is cropped and decoded through the SAME session with the
//! frozen `Table Recognition:` task tag; the SLANet-family cell-token
//! output converts to `<table>` HTML and appends to the page markdown.
//! Pages without detected tables take the byte-identical no-routing path
//! (zero extra VLM calls, zero markdown mutation).
//!
//! v1 splice semantics: routed tables append at the end of the page
//! markdown under a marker comment. The official evaluator pairs tables by
//! `<table>` tag presence, so positional refinement is a later concern.

use std::collections::BTreeSet;

use crate::ocr::prompt::DEFAULT_MAX_OUTPUT_TOKENS;
use crate::reread::crop_region;
use crate::state::{PageArtifactResult, RenderedPage};
use ocrx_inference_api::{GenerationParams, ImageInput, TaskRequest};
use ocrx_primitives::CancellationToken;

/// The frozen `Table Recognition:` task-tag prompt (chat-template
/// scaffolding identical to the main pack; the tag selects the table
/// structure output format — cell tokens, not prose).
pub const TABLE_RECOGNITION_V1: &str = "User: Table Recognition:\nAssistant:\n";

/// Prompt identity for the checkpoint compatibility record.
pub const TABLE_ROUTING_PROMPT_ID: &str = "table-recognition";
pub const TABLE_ROUTING_PROMPT_VERSION: &str = "table-recognition-v1";

/// Routing state carried per document (`RereadArms.table_routing`).
pub struct TableRoutingState {
    pub detector: ocrx_layout::detector::LayoutDetector,
    pub conf: f64,
}

/// The layout side of the gate, abstracted for testability: yields table
/// bounding boxes in original-page pixels, sorted top-left.
pub trait TableRegionSource {
    /// # Errors
    ///
    /// Implementation-defined (the real detector maps `LayoutError`).
    fn detect_tables(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<Vec<[u32; 4]>, LayoutIoError>;
}

pub type LayoutIoError = std::io::Error;

impl TableRegionSource for TableRoutingState {
    fn detect_tables(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> Result<Vec<[u32; 4]>, LayoutIoError> {
        let regions = self
            .detector
            .detect(width, height, rgb8, self.conf as f32)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(regions
            .into_iter()
            .filter(|region| region.class_id == ocrx_layout::TABLE_CLASS_ID)
            .map(|region| region.bbox)
            .collect())
    }
}

/// The session side, abstracted for testability: decodes one cropped table
/// region through the VLM with the frozen task tag.
pub trait TableTagDecoder {
    /// # Errors
    ///
    /// Session/decode failures as I/O errors.
    fn decode_table(&mut self, crop: &RenderedPage) -> std::io::Result<String>;
}

/// Real decoder: rides the session exactly like `SessionTableDecoder`, but
/// with the `Table Recognition:` tag and the adapter-default token budget.
pub struct SessionTableTagDecoder<'s> {
    pub session: &'s mut dyn ocrx_inference_api::InferenceSession,
    pub max_output_tokens: u32,
    pub image_id: String,
}

impl TableTagDecoder for SessionTableTagDecoder<'_> {
    fn decode_table(&mut self, crop: &RenderedPage) -> std::io::Result<String> {
        let generation = GenerationParams {
            max_output_tokens: if self.max_output_tokens == 0 {
                DEFAULT_MAX_OUTPUT_TOKENS
            } else {
                self.max_output_tokens
            },
            temperature_milli: 0,
            thinking: false,
        };
        let image = ImageInput::new(
            self.image_id.clone(),
            crop.width,
            crop.height,
            crop.rgb8.clone(),
        )
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
        let request = TaskRequest::new(TABLE_RECOGNITION_V1, vec![image], generation)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
        let cancellation = CancellationToken::new();
        let response = self
            .session
            .submit(request, &cancellation, &mut |_| {})
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(response.raw_text.trim().to_owned())
    }
}

/// Runs the routing gate over one decoded page: detect → crop → tag decode
/// → HTML, appending routed tables to `artifact.markdown`. `pages` warnings
/// ride the structured channel (`table_routed:<n>`, `table_routed_skipped:<n>`).
///
/// # Errors
///
/// Layout or session failures propagate (the gate layer decides degrade
/// semantics; the default run arms routing best-effort).
pub fn apply_table_routing<S, D>(
    page: u32,
    page_image: &RenderedPage,
    artifact: &mut PageArtifactResult,
    source: &mut S,
    decoder: &mut D,
    warnings: &mut BTreeSet<String>,
) -> std::io::Result<()>
where
    S: TableRegionSource + ?Sized,
    D: TableTagDecoder + ?Sized,
{
    let bboxes = source.detect_tables(page_image.width, page_image.height, &page_image.rgb8)?;
    if bboxes.is_empty() {
        return Ok(());
    }
    let mut routed = Vec::new();
    let mut skipped = 0usize;
    for (ordinal, bbox) in bboxes.iter().enumerate() {
        let crop = crop_region(
            page_image,
            (
                f64::from(bbox[0]),
                f64::from(bbox[1]),
                f64::from(bbox[2]),
                f64::from(bbox[3]),
            ),
        )?;
        let raw = decoder.decode_table(&crop)?;
        let html = ocrx_paddleocrvl::html::cell_tokens_to_html(&raw);
        if html.is_empty() {
            skipped += 1;
            continue;
        }
        routed.push(format!(
            "<!-- ocrx:table-routing page={page} ordinal={ordinal} bbox={},{},{},{} -->\n{}",
            bbox[0], bbox[1], bbox[2], bbox[3], html
        ));
    }
    if routed.is_empty() {
        if skipped > 0 {
            warnings.insert(format!("table_routed_skipped:{skipped}"));
        }
        return Ok(());
    }
    artifact.markdown.push_str("\n<!-- ocrx:table-routing -->\n");
    for fragment in &routed {
        artifact.markdown.push_str(fragment);
        artifact.markdown.push('\n');
    }
    warnings.insert(format!("table_routed:{}", routed.len()));
    if skipped > 0 {
        warnings.insert(format!("table_routed_skipped:{skipped}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::prompt::DEFAULT_MAX_OUTPUT_TOKENS;

    struct FakeSource {
        boxes: Vec<[u32; 4]>,
    }

    impl TableRegionSource for FakeSource {
        fn detect_tables(
            &mut self,
            _width: u32,
            _height: u32,
            _rgb8: &[u8],
        ) -> Result<Vec<[u32; 4]>, LayoutIoError> {
            Ok(self.boxes.clone())
        }
    }

    struct FakeDecoder {
        raw: String,
    }

    impl TableTagDecoder for FakeDecoder {
        fn decode_table(&mut self, _crop: &RenderedPage) -> std::io::Result<String> {
            Ok(self.raw.clone())
        }
    }

    fn page(width: u32, height: u32) -> RenderedPage {
        RenderedPage::new(width, height, vec![128_u8; usize::try_from(width * height * 3).unwrap()])
            .expect("page renders")
    }

    fn artifact() -> PageArtifactResult {
        PageArtifactResult {
            png: None,
            markdown: "body text\n".to_owned(),
            page_json: String::new(),
            truncated: false,
            degenerated: false,
            warnings: Vec::new(),
            think_blocks_stripped: 0,
            raw_output: String::new(),
            reread_tables: 0,
            reread_replaced: 0,
            reread_detail_json: String::new(),
            trigger_state_json: String::new(),
        }
    }

    #[test]
    fn routes_detected_tables_into_appended_html() {
        let mut source = FakeSource {
            boxes: vec![[10, 10, 100, 80], [10, 200, 100, 260]],
        };
        let mut decoder = FakeDecoder {
            raw: "<fcel>a<nl><fcel>b<nl>".to_owned(),
        };
        let page = page(400, 600);
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_table_routing(
            7,
            &page,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
        )
        .expect("routing succeeds");
        assert!(artifact.markdown.starts_with("body text\n"), "body untouched");
        assert!(artifact.markdown.contains("<!-- ocrx:table-routing -->"));
        assert_eq!(
            artifact.markdown.matches("<table>").count(),
            2,
            "{}",
            artifact.markdown
        );
        assert!(artifact.markdown.contains("ordinal=0"));
        assert!(artifact.markdown.contains("ordinal=1"));
        assert!(warnings.contains("table_routed:2"));
        assert!(artifact.markdown.contains("<td>a</td>"));
    }

    #[test]
    fn no_tables_leaves_the_artifact_byte_identical() {
        let mut source = FakeSource { boxes: Vec::new() };
        let mut decoder = FakeDecoder { raw: String::new() };
        let page = page(400, 600);
        let mut artifact = artifact();
        let before = artifact.markdown.clone();
        let mut warnings = BTreeSet::new();
        apply_table_routing(
            1,
            &page,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
        )
        .expect("routing succeeds");
        assert_eq!(artifact.markdown, before);
        assert!(warnings.is_empty());
    }

    #[test]
    fn empty_cell_token_output_counts_as_skipped() {
        let mut source = FakeSource {
            boxes: vec![[10, 10, 100, 80]],
        };
        let mut decoder = FakeDecoder { raw: "no tokens".to_owned() };
        let page = page(400, 600);
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_table_routing(
            1,
            &page,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
        )
        .expect("routing succeeds");
        assert_eq!(artifact.markdown, "body text\n");
        assert!(warnings.contains("table_routed_skipped:1"));
    }

    #[test]
    fn crop_is_passed_to_the_decoder_with_page_dimensions() {
        // The decoder receives the CROPPED page (its own width/height), not
        // the full-page bitmap — the image id keys the session fake.
        struct RecordingDecoder {
            seen: Vec<(u32, u32, usize)>,
        }
        impl TableTagDecoder for RecordingDecoder {
            fn decode_table(&mut self, crop: &RenderedPage) -> std::io::Result<String> {
                self.seen.push((crop.width, crop.height, crop.rgb8.len()));
                Ok("<fcel>x<nl>".to_owned())
            }
        }
        let mut source = FakeSource {
            boxes: vec![[20, 30, 110, 130]],
        };
        let mut decoder = RecordingDecoder { seen: Vec::new() };
        let page = page(400, 600);
        let mut artifact = artifact();
        let mut warnings = BTreeSet::new();
        apply_table_routing(
            3,
            &page,
            &mut artifact,
            &mut source,
            &mut decoder,
            &mut warnings,
        )
        .expect("routing succeeds");
        // crop_region rounds the bbox exactly: 90x100 px, 27000 bytes.
        assert_eq!(decoder.seen, vec![(90, 100, 27_000)]);
    }

    #[test]
    fn default_token_budget_follows_the_platform_constant() {
        assert_eq!(DEFAULT_MAX_OUTPUT_TOKENS, 16_384);
    }
}
