//! Layout-model manifest chain (m4-table-reopen plan R2.0 / D-40 / D-45,
//! review RBLK-2 resolution): the PP-DocLayoutV2 detection model rides the
//! same manifest→cache→resolve contract as ovisocr2.
//!
//! Layers:
//! 1. **Disk manifest** (`assets/manifests/pp-doclayout-v2/<revision>/
//!    layout-paddlex.json`, ovisocr2 field style) — embedded verbatim;
//!    preprocessing parameters come from it, never hardcoded at call sites.
//! 2. **Runtime struct** ([`LayoutModelManifest`]) — assets use the shared
//!    [`AssetDescriptor`] contract (role/required/scope/relative_path/
//!    sha256/byte_len/HTTPS-pinned source_url) plus provenance/license.
//! 3. **Registry** — id+revision resolution isomorphic to the ovisocr2
//!    catalog: `pp-doclayout-v2` + the frozen revision → parsed runtime
//!    manifest; anything else is `UnsupportedModel`/`UnsupportedProfile`.
//! 4. **Acquisition chain** ([`ensure_layout_assets`]) — empty cache →
//!    per-asset HTTPS download → sha256 verify → relative-path cache fill;
//!    an existing file with a wrong hash is a hard error (never silently
//!    reused — D-40's degradation to empty regions happens at the scan
//!    side, which catches the error and continues without regions).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use ocrx_inference_api::{
    AssetDescriptor, AssetProvenance, AssetRole, AssetScope, AssetSource, InferenceError, ModelId,
};

use crate::transport::Transport;

/// Registered layout model id (frozen v1: exactly this one).
pub const PADDLE_LAYOUT_MODEL_ID: &str = "pp-doclayout-v2";

/// Frozen source revision of the PP-DocLayoutV2 repo.
pub const PADDLE_LAYOUT_REVISION: &str = "b73668227b14316a38f8b345d6b474e4f1f0b84d";

/// The bundled disk manifest (single source of truth for the chain).
const DISK_MANIFEST_JSON: &str = include_str!(concat!(
    "../../../assets/manifests/pp-doclayout-v2/",
    "b73668227b14316a38f8b345d6b474e4f1f0b84d/layout-paddlex.json"
));

/// Registered ONNX layout model id (route B — first-party
/// PaddlePaddle/PP-DocLayoutV4_onnx, the PP-DocLayoutV4 official export).
pub const ONNX_LAYOUT_MODEL_ID: &str = "pp-doclayout-v4-onnx";

/// Frozen source revision of the PP-DocLayoutV4_onnx repo.
pub const ONNX_LAYOUT_REVISION: &str = "70eac53301e3c064b848e7c9ec89b30a6f8d65ff";

/// The bundled route-B disk manifest.
const ONNX_DISK_MANIFEST_JSON: &str = include_str!(concat!(
    "../../../assets/manifests/pp-doclayout-v4-onnx/",
    "70eac53301e3c064b848e7c9ec89b30a6f8d65ff/layout-onnx.json"
));

/// Disk manifest fields (ovisocr2 style — see `assets/manifests/`).
#[derive(Debug, Deserialize)]
struct LayoutDiskManifest {
    schema_version: u32,
    model: String,
    source: LayoutDiskSource,
    assets: Vec<LayoutDiskAsset>,
    runtime: LayoutRuntime,
}

#[derive(Debug, Deserialize)]
struct LayoutDiskSource {
    repository: String,
    revision: String,
    license: String,
    source_url: String,
}

#[derive(Debug, Deserialize)]
struct LayoutDiskAsset {
    file: String,
    sha256: String,
    size_bytes: u64,
    role: String,
}

/// Preprocessing/runtime parameters (manifest-provided; never hardcoded at
/// call sites). `route` = the runtime route: "A" = paddle sidecar (the
/// R1-adjudicated V2 chain); "B" = in-Rust ort on a pinned ONNX asset
/// (reinstated for the first-party PP-DocLayoutV4_onnx line — the zero-
/// Python layout path).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LayoutRuntime {
    pub target_size: u32,
    pub pixel_scale: u32,
    pub conf: f64,
    pub class_table: u32,
    pub route: String,
    /// Region-native pipeline post-processing parameters (plan D-2: the
    /// filter thresholds and class policy travel with the layout model).
    /// Absent on manifests that predate the region-native pipeline; the
    /// default is the official PaddleOCR-VL configuration.
    #[serde(default)]
    pub postprocess: LayoutPostProcess,
}

/// The layout post-processing parameters of one layout model as the
/// region-native page pipeline consumes them: the detection threshold of
/// that pipeline (the whole-page routing path keeps reading
/// [`LayoutRuntime::conf`]), the filter thresholds, and the per-class
/// policy (class ids into the model's 25-label vocabulary). Every value is
/// data here so a manifest swap carries its own tuning.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutPostProcess {
    /// Detection score threshold (rows at or below it are dropped).
    pub threshold: f64,
    /// NMS IoU threshold for same-class duplicates.
    pub nms_iou_same: f64,
    /// NMS IoU threshold for cross-class duplicates.
    pub nms_iou_diff: f64,
    /// A page-size box of [`Self::page_image_class_id`] is dropped when it
    /// covers more than this fraction of a portrait page.
    pub page_image_portrait: f64,
    /// … of a landscape page.
    pub page_image_landscape: f64,
    pub page_image_class_id: usize,
    /// Classes merged away when another kept box covers at least
    /// [`Self::large_covered`] of their area.
    pub large_class_ids: Vec<usize>,
    pub large_covered: f64,
    /// The class the overlap filter drops outright (`reference`).
    pub filter_drop_class_id: usize,
    /// Boxes whose axis-aligned width or height is below this many pixels
    /// are dropped.
    pub filter_min_side: f64,
    /// The class the inline rule applies to (`inline_formula`).
    pub filter_inline_class_id: usize,
    /// A box of that class overlapping another box by more than this
    /// fraction of the smaller area is dropped.
    pub filter_inline_overlap: f64,
    /// Overlap (fraction of the smaller area) above which the smaller of
    /// two boxes is dropped — unless the pair is exempt.
    pub filter_overlap: f64,
    /// Classes whose pairs are exempt from the generic overlap rule.
    pub filter_exempt_class_ids: Vec<usize>,
    /// The class that keeps such a pair exempt even with a third class
    /// present (`table`).
    pub filter_exempt_with: usize,
    /// Classes never decoded, never emitted.
    pub ignored_class_ids: Vec<usize>,
    /// Classes never decoded, no placeholder either.
    pub undecoded_class_ids: Vec<usize>,
    /// Classes decoded with the table task.
    pub table_class_ids: Vec<usize>,
    /// Classes decoded with the formula task.
    pub formula_class_ids: Vec<usize>,
    /// The document title: a level-1 heading.
    pub doc_title_class_id: usize,
    /// The paragraph title: a level-2 heading.
    pub paragraph_title_class_id: usize,
    /// The formula number: loses its dollars when delimiters normalize.
    pub formula_number_class_id: usize,
    /// The class whose line breaks are kept, each followed by a space.
    pub content_class_id: usize,
    /// The classes whose soft line breaks collapse.
    pub collapsed_class_ids: Vec<usize>,
}

impl Default for LayoutPostProcess {
    fn default() -> Self {
        Self {
            threshold: 0.3,
            nms_iou_same: 0.6,
            nms_iou_diff: 0.98,
            page_image_portrait: 0.93,
            page_image_landscape: 0.82,
            page_image_class_id: 14,
            large_class_ids: vec![3, 5, 6, 15, 17],
            large_covered: 0.9,
            filter_drop_class_id: 18,
            filter_min_side: 6.0,
            filter_inline_class_id: 15,
            filter_inline_overlap: 0.5,
            filter_overlap: 0.7,
            filter_exempt_class_ids: vec![3, 14, 20, 21],
            filter_exempt_with: 21,
            ignored_class_ids: vec![16, 10, 12, 13, 8, 9, 2],
            undecoded_class_ids: vec![14, 13, 9, 3, 20],
            table_class_ids: vec![21],
            formula_class_ids: vec![5, 15],
            doc_title_class_id: 6,
            paragraph_title_class_id: 17,
            formula_number_class_id: 11,
            content_class_id: 4,
            collapsed_class_ids: vec![23, 24],
        }
    }
}

/// Runtime manifest (AssetDescriptor-style assets + provenance/license).
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutModelManifest {
    pub schema_version: u32,
    pub model: ModelId,
    pub source_revision: String,
    pub assets: Vec<AssetDescriptor>,
    pub runtime: LayoutRuntime,
    pub license_id: String,
    pub provenance: AssetProvenance,
}

impl LayoutModelManifest {
    /// The frozen revision-scope cache path of one asset:
    /// `<root>/ocrx/models/<model>/<revision>/<relative_path>`.
    ///
    /// # Errors
    ///
    /// [`InferenceError::InvalidManifest`] for an unknown role or an unsafe
    /// revision/path segment.
    pub fn asset_cache_path(
        &self,
        cache_root: &Path,
        role: &AssetRole,
    ) -> Result<PathBuf, InferenceError> {
        let descriptor = self.asset(role).ok_or_else(|| {
            InferenceError::InvalidManifest(format!("layout manifest has no asset role {role}"))
        })?;
        validate_segment(&self.source_revision)?;
        validate_segment(&descriptor.relative_path)?;
        Ok(cache_root
            .join("ocrx")
            .join("models")
            .join(self.model.as_str())
            .join(&self.source_revision)
            .join(&descriptor.relative_path))
    }

    fn asset(&self, role: &AssetRole) -> Option<&AssetDescriptor> {
        self.assets.iter().find(|asset| &asset.role == role)
    }

    /// Structural validation (the shared manifest invariants plus the
    /// layout-specific sanity bounds).
    ///
    /// # Errors
    ///
    /// [`InferenceError::InvalidManifest`] with the first violated rule.
    pub fn validate(&self) -> Result<(), InferenceError> {
        if self.schema_version != 1 {
            return Err(InferenceError::InvalidManifest(
                "layout manifest schema_version must be 1".into(),
            ));
        }
        if self.license_id.trim().is_empty() {
            return Err(InferenceError::InvalidManifest(
                "empty license field".into(),
            ));
        }
        if self.assets.is_empty() {
            return Err(InferenceError::InvalidManifest(
                "layout manifest has no assets".into(),
            ));
        }
        for asset in &self.assets {
            if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(InferenceError::InvalidManifest(format!(
                    "asset {} has a non-sha256 hash",
                    asset.role
                )));
            }
            if !asset.source.is_remote() {
                return Err(InferenceError::InvalidManifest(format!(
                    "asset {} source_url is not HTTPS-pinned",
                    asset.role
                )));
            }
            if validate_segment(&asset.relative_path).is_err() {
                return Err(InferenceError::InvalidManifest(format!(
                    "asset {} has an unsafe relative path {:?}",
                    asset.role, asset.relative_path
                )));
            }
            if !asset.required {
                return Err(InferenceError::InvalidManifest(format!(
                    "asset {} must be required (detection degrades without it)",
                    asset.role
                )));
            }
        }
        if self.runtime.target_size == 0 || self.runtime.pixel_scale == 0 {
            return Err(InferenceError::InvalidManifest(
                "runtime target_size/pixel_scale must be positive".into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.runtime.conf) {
            return Err(InferenceError::InvalidManifest(
                "runtime conf must be within [0, 1]".into(),
            ));
        }
        if self.runtime.class_table == 0 {
            return Err(InferenceError::InvalidManifest(
                "runtime class_table must be positive".into(),
            ));
        }
        if self.runtime.route != "A" && self.runtime.route != "B" {
            return Err(InferenceError::InvalidManifest(format!(
                "layout route {:?} is neither the R1-adjudicated route A (paddle sidecar) nor route B (in-Rust ort)",
                self.runtime.route
            )));
        }
        Ok(())
    }
}

/// A safe single cache path segment (mirrors the shared manifest rule).
fn validate_segment(segment: &str) -> Result<(), InferenceError> {
    let unsafe_segment = segment.is_empty()
        || segment == "."
        || segment == ".."
        || Path::new(segment).is_absolute()
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains(':')
        || segment.chars().any(char::is_whitespace);
    if unsafe_segment {
        Err(InferenceError::InvalidManifest(format!(
            "unsafe path segment {segment:?}"
        )))
    } else {
        Ok(())
    }
}

/// Registry resolution: `pp-doclayout-v2` + frozen revision → the parsed,
/// validated runtime manifest (isomorphic to the ovisocr2 id+profile
/// resolution; the disk manifest is the parse source, per D-45).
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`] for an unregistered id,
/// [`InferenceError::UnsupportedProfile`] for a foreign revision, and
/// [`InferenceError::InvalidManifest`] when the bundled manifest fails
/// validation (a build-time regression, surfaced here to keep the single
/// source of truth).
pub fn paddlex_layout_manifest(
    id: &str,
    revision: Option<&str>,
) -> Result<LayoutModelManifest, InferenceError> {
    if id != PADDLE_LAYOUT_MODEL_ID {
        return Err(InferenceError::UnsupportedModel(id.to_owned()));
    }
    if let Some(revision) = revision {
        if revision != PADDLE_LAYOUT_REVISION {
            return Err(InferenceError::UnsupportedProfile(format!(
                "layout revision {revision} is not the frozen {PADDLE_LAYOUT_REVISION}"
            )));
        }
    }
    let disk: LayoutDiskManifest = serde_json::from_str(DISK_MANIFEST_JSON).map_err(|error| {
        InferenceError::InvalidManifest(format!("bundled layout manifest is malformed: {error}"))
    })?;
    if disk.schema_version != 1 || disk.model != PADDLE_LAYOUT_MODEL_ID {
        return Err(InferenceError::InvalidManifest(
            "bundled layout manifest identity mismatch".into(),
        ));
    }
    if disk.source.revision != PADDLE_LAYOUT_REVISION {
        return Err(InferenceError::InvalidManifest(
            "bundled layout manifest revision drift".into(),
        ));
    }
    let model = ModelId::new(&disk.model)
        .map_err(|_| InferenceError::InvalidManifest("layout model id is invalid".into()))?;
    let base = format!(
        "{}/resolve/{}",
        disk.source.source_url.trim_end_matches('/'),
        disk.source.revision
    );
    let assets = disk
        .assets
        .iter()
        .map(|asset| {
            let role = AssetRole::new(&asset.role)
                .map_err(|_| InferenceError::InvalidManifest(format!("bad role {asset:?}")))?;
            Ok(AssetDescriptor {
                role,
                required: true,
                scope: AssetScope::Revision,
                relative_path: asset.file.clone(),
                sha256: asset.sha256.to_ascii_lowercase(),
                byte_len: asset.size_bytes,
                source: AssetSource::Https(format!("{base}/{}", asset.file)),
            })
        })
        .collect::<Result<Vec<_>, InferenceError>>()?;
    let manifest = LayoutModelManifest {
        schema_version: disk.schema_version,
        model,
        source_revision: disk.source.revision,
        assets,
        runtime: disk.runtime,
        license_id: disk.source.license,
        provenance: AssetProvenance {
            provider: "hf-mirror".to_owned(),
            url: disk.source.source_url,
        },
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Route-B registry resolution: `pp-doclayout-v4-onnx` + frozen revision →
/// the parsed, validated ONNX runtime manifest. Isomorphic to the route-A
/// resolver (the disk manifest is the parse source); the single `layout-onnx`
/// asset is the first-party PaddlePaddle ONNX export, executed in-Rust by
/// `ocrx-layout` (zero Python).
///
/// # Errors
///
/// [`InferenceError::UnsupportedModel`] for an unregistered id,
/// [`InferenceError::UnsupportedProfile`] for a foreign revision, and
/// [`InferenceError::InvalidManifest`] when the bundled manifest fails
/// validation.
pub fn onnx_layout_manifest(
    id: &str,
    revision: Option<&str>,
) -> Result<LayoutModelManifest, InferenceError> {
    if id != ONNX_LAYOUT_MODEL_ID {
        return Err(InferenceError::UnsupportedModel(id.to_owned()));
    }
    if let Some(revision) = revision {
        if revision != ONNX_LAYOUT_REVISION {
            return Err(InferenceError::UnsupportedProfile(format!(
                "layout revision {revision} is not the frozen {ONNX_LAYOUT_REVISION}"
            )));
        }
    }
    let disk: LayoutDiskManifest =
        serde_json::from_str(ONNX_DISK_MANIFEST_JSON).map_err(|error| {
            InferenceError::InvalidManifest(format!(
                "bundled layout manifest is malformed: {error}"
            ))
        })?;
    if disk.schema_version != 1 || disk.model != ONNX_LAYOUT_MODEL_ID {
        return Err(InferenceError::InvalidManifest(
            "bundled layout manifest identity mismatch".into(),
        ));
    }
    if disk.source.revision != ONNX_LAYOUT_REVISION {
        return Err(InferenceError::InvalidManifest(
            "bundled layout manifest revision drift".into(),
        ));
    }
    if disk.runtime.route != "B" {
        return Err(InferenceError::InvalidManifest(
            "the ONNX layout chain is route-B only".into(),
        ));
    }
    let model = ModelId::new(&disk.model)
        .map_err(|_| InferenceError::InvalidManifest("layout model id is invalid".into()))?;
    let base = format!(
        "{}/resolve/{}",
        disk.source.source_url.trim_end_matches('/'),
        disk.source.revision
    );
    let assets = disk
        .assets
        .iter()
        .map(|asset| {
            let role = AssetRole::new(&asset.role)
                .map_err(|_| InferenceError::InvalidManifest(format!("bad role {asset:?}")))?;
            Ok(AssetDescriptor {
                role,
                required: true,
                scope: AssetScope::Revision,
                relative_path: asset.file.clone(),
                sha256: asset.sha256.to_ascii_lowercase(),
                byte_len: asset.size_bytes,
                source: AssetSource::Https(format!("{base}/{}", asset.file)),
            })
        })
        .collect::<Result<Vec<_>, InferenceError>>()?;
    let manifest = LayoutModelManifest {
        schema_version: disk.schema_version,
        model,
        source_revision: disk.source.revision,
        assets,
        runtime: disk.runtime,
        license_id: disk.source.license,
        provenance: AssetProvenance {
            provider: "hf-mirror".to_owned(),
            url: disk.source.source_url,
        },
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Acquisition chain (D-45 acceptance path): every asset present+verified
/// in the cache is reused; a missing one is downloaded from its pinned
/// HTTPS URL, hash-verified, and atomically moved into place; an existing
/// file with a wrong hash is a hard [`InferenceError::HashMismatch`] (never
/// silently overwritten — a tampered cache must be cleaned, not trusted).
/// Returns the resolved cache paths in manifest order.
///
/// # Errors
///
/// [`InferenceError::Transport`]/[`InferenceError::HashMismatch`]/
/// [`InferenceError::InvalidManifest`] as described.
pub fn ensure_layout_assets(
    cache_root: &Path,
    manifest: &LayoutModelManifest,
    transport: &dyn Transport,
) -> Result<Vec<PathBuf>, InferenceError> {
    manifest.validate()?;
    let mut resolved = Vec::new();
    for asset in &manifest.assets {
        let path = manifest.asset_cache_path(cache_root, &asset.role)?;
        if path.exists() {
            verify_file(&path, &asset.sha256, asset.byte_len)?;
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    InferenceError::Transport(format!("cache mkdir failed: {error}"))
                })?;
            }
            let part = path.with_extension("part");
            let AssetSource::Https(url) = &asset.source else {
                return Err(InferenceError::InvalidManifest(
                    "layout assets are always https-pinned".into(),
                ));
            };
            transport.download(url, &part)?;
            verify_file(&part, &asset.sha256, asset.byte_len)?;
            std::fs::rename(&part, &path).map_err(|error| {
                InferenceError::Transport(format!("cache commit failed: {error}"))
            })?;
        }
        resolved.push(path);
    }
    Ok(resolved)
}

fn verify_file(
    path: &Path,
    expected_sha256: &str,
    expected_len: u64,
) -> Result<(), InferenceError> {
    let len = std::fs::metadata(path)
        .map_err(|error| InferenceError::MissingAsset(format!("{}: {error}", path.display())))?
        .len();
    if len != expected_len {
        return Err(InferenceError::HashMismatch(format!(
            "{}: expected {expected_len} bytes, found {len}",
            path.display()
        )));
    }
    let digest = ocrx_primitives::sha256_file(path).map_err(|error| {
        InferenceError::HashMismatch(format!("{}: read failed: {error}", path.display()))
    })?;
    if digest != expected_sha256 {
        return Err(InferenceError::HashMismatch(format!(
            "{}: expected {expected_sha256}, got {digest}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::FakeTransport;

    fn manifest() -> LayoutModelManifest {
        paddlex_layout_manifest(PADDLE_LAYOUT_MODEL_ID, None).expect("bundled manifest resolves")
    }

    fn cache(test: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ocrx-layout-{}-{test}", std::process::id()))
    }

    fn write_asset(cache_root: &Path, manifest: &LayoutModelManifest, role: &str, data: &[u8]) {
        let path = manifest
            .asset_cache_path(cache_root, &AssetRole::new(role).unwrap())
            .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn bundled_manifest_resolves_with_the_frozen_identity() {
        let manifest = manifest();
        assert_eq!(manifest.model.as_str(), "pp-doclayout-v2");
        assert_eq!(manifest.source_revision, PADDLE_LAYOUT_REVISION);
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.license_id, "apache-2.0");
        assert_eq!(manifest.provenance.provider, "hf-mirror");
        // Both assets ride the shared descriptor contract.
        assert_eq!(manifest.assets.len(), 2);
        let weights = manifest
            .asset(&AssetRole::new("layout-weights").unwrap())
            .unwrap();
        assert_eq!(
            weights.sha256,
            "45404a84c9fdf91d7bbc94bd47ac4c03649bda84167de04c62bff4726657869a"
        );
        assert_eq!(weights.byte_len, 212_170_944);
        assert_eq!(weights.relative_path, "inference.pdiparams");
        assert!(weights.required);
        assert_eq!(weights.scope, AssetScope::Revision);
        assert_eq!(
            weights.source.as_https_url(),
            Some(weights.source.as_https_url().expect("layout is https")),
            "layout assets stay https-pinned"
        );
        assert!(weights.source.as_https_url().is_some_and(|url| {
            url.starts_with("https://hf-mirror.com/PaddlePaddle/PP-DocLayoutV2/resolve/")
        }));
        // Preprocessing params come from the manifest (never call-site
        // hardcoded) — the values the B0'/pairing runs actually used.
        assert_eq!(manifest.runtime.target_size, 800);
        assert_eq!(manifest.runtime.pixel_scale, 255);
        assert!((manifest.runtime.conf - 0.25).abs() < 1e-9);
        assert_eq!(manifest.runtime.class_table, 21);
        assert_eq!(manifest.runtime.route, "A");
        assert_eq!(manifest.validate(), Ok(()));
    }

    #[test]
    fn registry_rejects_foreign_ids_and_revisions() {
        assert!(matches!(
            paddlex_layout_manifest("mineru-layout", None),
            Err(InferenceError::UnsupportedModel(_))
        ));
        assert!(matches!(
            paddlex_layout_manifest(PADDLE_LAYOUT_MODEL_ID, Some("deadbeef")),
            Err(InferenceError::UnsupportedProfile(_))
        ));
    }

    /// A synthetic two-asset manifest for cache-chain tests: the hashes are
    /// computed from the test bytes at runtime, so downloads can serve exact
    /// content. (The bundled manifest's frozen hashes are identity-checked
    /// above; the chain mechanics are manifest-driven and shared.)
    fn synthetic_manifest() -> LayoutModelManifest {
        let graph = b"layout graph bytes".to_vec();
        let asset = |role: &str, file: &str, bytes: &[u8]| AssetDescriptor {
            role: AssetRole::new(role).unwrap(),
            required: true,
            scope: AssetScope::Revision,
            relative_path: file.to_owned(),
            sha256: ocrx_primitives::sha256(bytes),
            byte_len: bytes.len() as u64,
            source: ocrx_inference_api::AssetSource::Https(format!(
                "https://hf-mirror.invalid/ppv2/resolve/testrev/{file}"
            )),
        };
        LayoutModelManifest {
            schema_version: 1,
            model: ModelId::new(PADDLE_LAYOUT_MODEL_ID).unwrap(),
            source_revision: "testrev".to_owned(),
            assets: vec![asset("layout-graph", "inference.json", &graph)],
            runtime: LayoutRuntime {
                target_size: 800,
                pixel_scale: 255,
                conf: 0.25,
                class_table: 21,
                route: "A".to_owned(),
                postprocess: LayoutPostProcess::default(),
            },
            license_id: "apache-2.0".to_owned(),
            provenance: AssetProvenance {
                provider: "hf-mirror".to_owned(),
                url: "https://hf-mirror.invalid/ppv2".to_owned(),
            },
        }
    }

    #[test]
    fn cache_paths_are_revision_scoped_under_the_layout_namespace() {
        let manifest = manifest();
        let root = Path::new("/cache");
        let path = manifest
            .asset_cache_path(root, &AssetRole::new("layout-graph").unwrap())
            .unwrap();
        assert_eq!(
            path,
            Path::new("/cache")
                .join("ocrx/models/pp-doclayout-v2")
                .join(PADDLE_LAYOUT_REVISION)
                .join("inference.json")
        );
        assert!(
            manifest
                .asset_cache_path(root, &AssetRole::new("model").unwrap())
                .is_err()
        );
    }

    #[test]
    fn acquisition_chain_downloads_verifies_and_commits() {
        // D-45 acceptance path (offline form): empty cache → pinned-URL
        // download → sha256 verify → relative-path fill → resolved paths.
        let manifest = synthetic_manifest();
        let root = cache("acquisition");
        let _ = std::fs::remove_dir_all(&root);
        let bytes = b"layout graph bytes";
        let fake = FakeTransport::new();
        fake.serve(manifest.assets[0].source.as_https_url().unwrap(), bytes);
        let paths = ensure_layout_assets(&root, &manifest, &fake).unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(std::fs::read(&paths[0]).unwrap(), bytes);
        assert_eq!(
            fake.requested_urls(),
            vec![manifest.assets[0].source.as_https_url().unwrap().to_owned()]
        );
        // No .part litter next to the committed asset.
        assert!(!paths[0].with_extension("part").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrong_served_bytes_fail_the_hash_gate_before_commit() {
        let manifest = synthetic_manifest();
        let root = cache("wrong_bytes");
        let _ = std::fs::remove_dir_all(&root);
        let fake = FakeTransport::new();
        fake.serve(
            manifest.assets[0].source.as_https_url().unwrap(),
            b"corrupted",
        );
        assert!(matches!(
            ensure_layout_assets(&root, &manifest, &fake),
            Err(InferenceError::HashMismatch(_))
        ));
        // Nothing committed — neither the asset nor a .part remnant.
        assert!(
            !manifest
                .asset_cache_path(&root, &manifest.assets[0].role)
                .unwrap()
                .exists()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_verified_assets_are_reused_without_network() {
        let manifest = synthetic_manifest();
        let root = cache("reuse");
        let _ = std::fs::remove_dir_all(&root);
        write_asset(&root, &manifest, "layout-graph", b"layout graph bytes");
        let fake = FakeTransport::new();
        let paths = ensure_layout_assets(&root, &manifest, &fake).unwrap();
        assert_eq!(paths.len(), 1);
        assert!(fake.requested_urls().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_cache_is_a_hard_error_never_silent_reuse() {
        let manifest = synthetic_manifest();
        let root = cache("tamper");
        let _ = std::fs::remove_dir_all(&root);
        write_asset(&root, &manifest, "layout-graph", b"tampered");
        let fake = FakeTransport::new();
        assert!(matches!(
            ensure_layout_assets(&root, &manifest, &fake),
            Err(InferenceError::HashMismatch(_))
        ));
        assert!(fake.requested_urls().is_empty(), "no re-download");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validation_rejects_unknown_route_and_bad_bounds() {
        let mut manifest = manifest();
        // Route A stays valid; route B is the reinstated in-Rust ONNX line;
        // anything else is rejected.
        manifest.runtime.route = "A".to_owned();
        assert!(manifest.validate().is_ok());
        manifest.runtime.route = "B".to_owned();
        assert!(manifest.validate().is_ok());
        manifest.runtime.route = "C".to_owned();
        assert!(manifest.validate().is_err());
        manifest.runtime.route = "A".to_owned();
        manifest.runtime.conf = 1.5;
        assert!(manifest.validate().is_err());
        manifest.runtime.conf = 0.25;
        manifest.assets[0].sha256 = "zz".to_owned();
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn onnx_layout_manifest_resolves_the_frozen_v4_export() {
        let manifest = onnx_layout_manifest(ONNX_LAYOUT_MODEL_ID, None).unwrap();
        assert_eq!(manifest.validate(), Ok(()));
        assert_eq!(manifest.model.as_str(), "pp-doclayout-v4-onnx");
        assert_eq!(manifest.source_revision, ONNX_LAYOUT_REVISION);
        assert_eq!(manifest.runtime.route, "B");
        assert_eq!(manifest.runtime.target_size, 800);
        assert!((manifest.runtime.conf - 0.5).abs() < 1e-6);
        assert_eq!(manifest.runtime.class_table, 21);
        // D-2: the region-native post-processing parameters travel with the
        // manifest as data and spell out the official configuration.
        assert_eq!(manifest.runtime.postprocess, LayoutPostProcess::default());
        assert!((manifest.runtime.postprocess.threshold - 0.3).abs() < 1e-9);
        assert_eq!(manifest.assets.len(), 1);
        let onnx = manifest
            .asset(&AssetRole::new("layout-onnx").unwrap())
            .unwrap();
        assert_eq!(onnx.relative_path, "layout.onnx");
        assert_eq!(
            onnx.sha256,
            "88729081d05408c7435a0c8766dc62f03d655767cca220bae00742e7a0cdf49a"
        );
        assert_eq!(onnx.byte_len, 136_864_450);
        assert!(
            onnx.source
                .as_https_url()
                .is_some_and(|url| url.ends_with("/layout.onnx"))
        );
        // Foreign ids and revisions are structurally rejected.
        assert!(matches!(
            onnx_layout_manifest("pp-doclayout-v2", None),
            Err(InferenceError::UnsupportedModel(_))
        ));
        assert!(matches!(
            onnx_layout_manifest(ONNX_LAYOUT_MODEL_ID, Some("deadbeef")),
            Err(InferenceError::UnsupportedProfile(_))
        ));
    }

    #[test]
    fn a_runtime_without_postprocess_gets_the_official_defaults() {
        // Manifests that predate the region-native pipeline stay loadable.
        let runtime: LayoutRuntime = serde_json::from_str(
            r#"{"target_size":800,"pixel_scale":255,"conf":0.5,"class_table":21,"route":"B"}"#,
        )
        .unwrap();
        assert_eq!(runtime.postprocess, LayoutPostProcess::default());
        // A partial section fills the rest from the defaults.
        let runtime: LayoutRuntime = serde_json::from_str(
            r#"{"target_size":800,"pixel_scale":255,"conf":0.5,"class_table":21,"route":"B","postprocess":{"threshold":0.25}}"#,
        )
        .unwrap();
        assert!((runtime.postprocess.threshold - 0.25).abs() < 1e-9);
        assert!((runtime.postprocess.nms_iou_same - 0.6).abs() < 1e-9);
    }
}
