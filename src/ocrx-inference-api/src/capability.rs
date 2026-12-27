//! Adapter capability profile (region-native pipeline plan §3.3).
//!
//! The model differences the scan branches on live here as DATA declared by
//! the protocol adapter — never as adapter-id matches inside the scan. A
//! profile states which page mode the adapter defaults to, which region
//! tasks it can decode (prompt bytes + output cap per region kind), the wire
//! format its table task emits, and the image budget / batch depth the
//! region-native path runs with.
//!
//! Boundary rules hold as everywhere in this crate: a profile carries no
//! page number, path, or parsing rule. Nothing here is PDF-specific.

use crate::backend::{IMAGE_MARKER, ImageBudget, ImagePlacement};
use crate::error::InferenceError;
use crate::task::RepetitionGuard;

/// How one page is turned into text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageMode {
    /// One whole-page task per page (the Ovis family; every adapter's
    /// behavior before the region-native pipeline).
    #[default]
    WholePage,
    /// Layout detection → one task per region → assembly (plan §3).
    RegionNative,
}

impl PageMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WholePage => "whole-page",
            Self::RegionNative => "region-native",
        }
    }
}

/// The `--page-pipeline auto|whole-page|region-native` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PagePipelineSelector {
    /// The adapter's declared default.
    #[default]
    Auto,
    WholePage,
    RegionNative,
}

impl PagePipelineSelector {
    /// Parses one CLI spelling; `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "whole-page" => Some(Self::WholePage),
            "region-native" => Some(Self::RegionNative),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WholePage => "whole-page",
            Self::RegionNative => "region-native",
        }
    }
}

/// The wire format a table task emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableWireFormat {
    /// PaddleOCR-VL's tagged cells (`<fcel>…</fcel>`, `<nl>`, …), converted
    /// to HTML by the scan.
    #[default]
    Otsl,
    Html,
    Markdown,
}

/// What a layout region is decoded as. Titles and body text share a task
/// tag on PaddleOCR-VL but stay distinct kinds: the assembly prefixes them
/// differently, and another model may declare its own title task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegionKind {
    Text,
    Title,
    Table,
    Formula,
}

impl RegionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Title => "title",
            Self::Table => "table",
            Self::Formula => "formula",
        }
    }
}

/// One decodable region kind: the full prompt bytes (image marker included
/// when the placement is in-prompt) and the output cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionTaskSpec {
    pub kind: RegionKind,
    pub prompt: String,
    pub max_output_tokens: u32,
}

/// An adapter's declared capabilities. The [`Default`] is the whole-page
/// profile every adapter had before the region-native pipeline: no region
/// tasks, no declared image budget, serial region decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityProfile {
    /// The mode `--page-pipeline auto` resolves to.
    pub page_mode: PageMode,
    /// Region kinds the adapter decodes; empty = region-native unsupported.
    pub region_tasks: Vec<RegionTaskSpec>,
    pub table_wire_format: TableWireFormat,
    /// The image token budget the model's own projector metadata declares.
    /// `None` = the adapter declares nothing and the scan-level fixed budget
    /// applies.
    pub image_budget: Option<ImageBudget>,
    /// Tasks per `submit_window` batch on the region-native path (plan D-4:
    /// batches never cross a page boundary).
    pub region_batch_depth: u32,
    /// The repetition-loop policy of the region-native decode. The default
    /// keeps the runtime's frozen early stop; an adapter whose own output
    /// cleanup bounds repetition declares [`RepetitionGuard::Truncate`], so
    /// a legitimately repetitive region (a formula's spacing commands, a
    /// table cell that recurs row after row) decodes to its EOS or its cap
    /// instead of being cut short.
    pub region_repetition_guard: RepetitionGuard,
}

impl Default for CapabilityProfile {
    fn default() -> Self {
        Self {
            page_mode: PageMode::WholePage,
            region_tasks: Vec::new(),
            table_wire_format: TableWireFormat::Otsl,
            image_budget: None,
            region_batch_depth: 1,
            region_repetition_guard: RepetitionGuard::default(),
        }
    }
}

impl CapabilityProfile {
    /// Whether the region-native pipeline can run on this adapter.
    #[must_use]
    pub fn supports_region_native(&self) -> bool {
        !self.region_tasks.is_empty()
    }

    /// The task spec for one region kind.
    #[must_use]
    pub fn region_task(&self, kind: RegionKind) -> Option<&RegionTaskSpec> {
        self.region_tasks.iter().find(|spec| spec.kind == kind)
    }

    /// Where the region prompts put the image: every prompt carrying exactly
    /// one [`IMAGE_MARKER`] is in-prompt, no prompt carrying one is
    /// image-first. A mix — or an empty task list — is not a usable region
    /// profile and yields `None`.
    #[must_use]
    pub fn image_placement(&self) -> Option<ImagePlacement> {
        if self.region_tasks.is_empty() {
            return None;
        }
        let markers: Vec<usize> = self
            .region_tasks
            .iter()
            .map(|spec| spec.prompt.matches(IMAGE_MARKER).count())
            .collect();
        if markers.iter().all(|count| *count == 1) {
            Some(ImagePlacement::InPrompt)
        } else if markers.iter().all(|count| *count == 0) {
            Some(ImagePlacement::BeforePrompt)
        } else {
            None
        }
    }

    /// Resolves the requested page pipeline against this profile.
    ///
    /// # Errors
    ///
    /// [`InferenceError::UnsupportedCapability`] when region-native is asked
    /// for (explicitly, or as the profile's own default) but the adapter
    /// declares no region tasks.
    pub fn resolve_page_mode(
        &self,
        selector: PagePipelineSelector,
        adapter: &crate::AdapterId,
    ) -> Result<PageMode, InferenceError> {
        let mode = match selector {
            PagePipelineSelector::WholePage => PageMode::WholePage,
            PagePipelineSelector::RegionNative => PageMode::RegionNative,
            PagePipelineSelector::Auto => self.page_mode,
        };
        if mode == PageMode::RegionNative && !self.supports_region_native() {
            return Err(InferenceError::UnsupportedCapability(format!(
                "adapter {} declares no region tasks; --page-pipeline region-native is not available",
                adapter.as_str()
            )));
        }
        Ok(mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdapterId;

    fn adapter() -> AdapterId {
        AdapterId::new("unit").unwrap()
    }

    fn spec(kind: RegionKind, prompt: &str) -> RegionTaskSpec {
        RegionTaskSpec {
            kind,
            prompt: prompt.to_owned(),
            max_output_tokens: 64,
        }
    }

    #[test]
    fn default_profile_is_the_whole_page_pipeline_without_region_support() {
        let profile = CapabilityProfile::default();
        assert_eq!(profile.page_mode, PageMode::WholePage);
        assert!(profile.region_tasks.is_empty());
        assert!(!profile.supports_region_native());
        assert_eq!(profile.image_budget, None);
        assert_eq!(profile.region_batch_depth, 1);
        assert_eq!(profile.region_repetition_guard, RepetitionGuard::EarlyStop);
        assert_eq!(profile.image_placement(), None);
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::Auto, &adapter()),
            Ok(PageMode::WholePage)
        );
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::WholePage, &adapter()),
            Ok(PageMode::WholePage)
        );
        assert!(matches!(
            profile.resolve_page_mode(PagePipelineSelector::RegionNative, &adapter()),
            Err(InferenceError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn region_profile_resolves_every_selector_and_derives_the_placement() {
        let profile = CapabilityProfile {
            page_mode: PageMode::RegionNative,
            region_tasks: vec![
                spec(RegionKind::Text, "<__media__>OCR:"),
                spec(RegionKind::Table, "<__media__>Table Recognition:"),
            ],
            table_wire_format: TableWireFormat::Otsl,
            image_budget: Some(ImageBudget::range(144, 1280).unwrap()),
            region_batch_depth: 4,
            region_repetition_guard: RepetitionGuard::Truncate,
        };
        assert!(profile.supports_region_native());
        assert_eq!(profile.region_repetition_guard, RepetitionGuard::Truncate);
        assert_eq!(profile.image_placement(), Some(ImagePlacement::InPrompt));
        assert_eq!(
            profile.region_task(RegionKind::Table).map(|spec| spec.kind),
            Some(RegionKind::Table)
        );
        assert_eq!(profile.region_task(RegionKind::Formula), None);
        for selector in [
            PagePipelineSelector::Auto,
            PagePipelineSelector::RegionNative,
        ] {
            assert_eq!(
                profile.resolve_page_mode(selector, &adapter()),
                Ok(PageMode::RegionNative)
            );
        }
        assert_eq!(
            profile.resolve_page_mode(PagePipelineSelector::WholePage, &adapter()),
            Ok(PageMode::WholePage)
        );
        // Image-first prompts derive the other placement; a mix derives none.
        let mut first = profile.clone();
        for task in &mut first.region_tasks {
            task.prompt = task.prompt.replace(IMAGE_MARKER, "");
        }
        assert_eq!(first.image_placement(), Some(ImagePlacement::BeforePrompt));
        let mut mixed = profile.clone();
        mixed.region_tasks[1].prompt = "Table Recognition:".to_owned();
        assert_eq!(mixed.image_placement(), None);
    }

    #[test]
    fn an_inconsistent_profile_default_is_rejected_on_auto() {
        // Region-native declared as the default without the tasks to run it.
        let profile = CapabilityProfile {
            page_mode: PageMode::RegionNative,
            ..CapabilityProfile::default()
        };
        assert!(matches!(
            profile.resolve_page_mode(PagePipelineSelector::Auto, &adapter()),
            Err(InferenceError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn selector_spellings_round_trip() {
        for selector in [
            PagePipelineSelector::Auto,
            PagePipelineSelector::WholePage,
            PagePipelineSelector::RegionNative,
        ] {
            assert_eq!(
                PagePipelineSelector::parse(selector.as_str()),
                Some(selector)
            );
        }
        assert_eq!(PagePipelineSelector::parse("regions"), None);
        assert_eq!(PageMode::RegionNative.as_str(), "region-native");
        assert_eq!(PageMode::WholePage.as_str(), "whole-page");
    }
}
