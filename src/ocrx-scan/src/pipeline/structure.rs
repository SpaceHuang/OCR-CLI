//! The structure stage behind a port: layout detection and the official
//! post-processing of one rendered page yield the page's regions in
//! reading order. The page loop depends on the port only; the production
//! implementation owns the pinned ONNX detector and runs it under the
//! layout manifest's post-processing section (plan D-2).

use std::path::Path;

use ocrx_layout::LayoutError;
use ocrx_layout::detector::LayoutDetector;
use ocrx_layout::postprocess::{PostProcessConfig, Region, post_process};
use ocrx_models::layout::LayoutPostProcess;

use super::manifest::postprocess_config;

/// Layout detection plus post-processing for one rendered page.
pub trait LayoutSource {
    /// The kept regions of the page (`width × height` RGB8), in reading
    /// order.
    ///
    /// # Errors
    ///
    /// Detection and post-processing failures. The page loop fails the page
    /// (`layout_failed`); sibling pages continue.
    fn detect_regions(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> std::io::Result<Vec<Region>>;
}

/// Builds one document's [`LayoutSource`] from the resolved layout model.
pub trait LayoutSourceFactory {
    /// # Errors
    ///
    /// The model could not be loaded — a startup-class failure: the
    /// document fails before any page work.
    fn load(
        &mut self,
        model_path: &Path,
        postprocess: &LayoutPostProcess,
    ) -> Result<Box<dyn LayoutSource>, String>;
}

/// The production structure stage: the pinned ONNX layout detector under
/// the manifest's post-processing parameters.
pub struct DetectorSource {
    detector: LayoutDetector,
    config: PostProcessConfig,
}

impl DetectorSource {
    /// # Errors
    ///
    /// [`LayoutError::ModelLoad`] when the ONNX Runtime environment cannot
    /// be created or the graph fails to initialize.
    pub fn load(model_path: &Path, postprocess: &LayoutPostProcess) -> Result<Self, LayoutError> {
        Ok(Self {
            detector: LayoutDetector::load(model_path)?,
            config: postprocess_config(postprocess),
        })
    }
}

impl LayoutSource for DetectorSource {
    fn detect_regions(
        &mut self,
        width: u32,
        height: u32,
        rgb8: &[u8],
    ) -> std::io::Result<Vec<Region>> {
        let detections = self
            .detector
            .detect_full(width, height, rgb8)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        post_process(&detections, width, height, &self.config)
            .map_err(|error| std::io::Error::other(error.to_string()))
    }
}

/// The production factory: every document gets its own [`DetectorSource`],
/// like the whole-page routing path's detector.
#[derive(Debug, Clone, Copy, Default)]
pub struct DetectorFactory;

impl LayoutSourceFactory for DetectorFactory {
    fn load(
        &mut self,
        model_path: &Path,
        postprocess: &LayoutPostProcess,
    ) -> Result<Box<dyn LayoutSource>, String> {
        DetectorSource::load(model_path, postprocess)
            .map(|source| Box::new(source) as Box<dyn LayoutSource>)
            .map_err(|error| error.to_string())
    }
}
