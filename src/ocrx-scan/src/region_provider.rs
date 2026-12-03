//! Region provider port (m4-table-reopen plan R2.1, route A per the R1
//! adjudication): page regions come from the batch pre-detection sidecar,
//! which writes one regions JSON per document. The provider READS that
//! file — detection never runs on the scan hot path.
//!
//! Degradation semantics (frozen): missing file, malformed JSON, or a page
//! without an entry all yield EMPTY regions — the reread pipeline then
//! skips the page (original output preserved); the scan itself never
//! fails on region-provider problems.
//!
//! File schema (frozen, written by the sidecar with the R1b normalization
//! already applied — the provider trusts ordinals and only maps classes):
//!
//! ```json
//! {"schema_version": 1,
//!  "model_id": "pp-doclayout-v2",
//!  "revision": "<frozen>",
//!  "pages": [{"page": 1,
//!             "regions": [{"class": "table", "index_in_class": 0,
//!                          "bbox_px": [x0, y0, x1, y1], "conf": 0.93}]}]}
//! ```

use serde::Deserialize;

use crate::reread::{DetectedRegion, RegionClass};

/// Frozen route-A regions file schema version (D-71).
pub const REGIONS_SCHEMA_VERSION: u32 = 1;

/// Structured reasons a regions sidecar failed provenance/completeness checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionsValidationError {
    ReadFailed(String),
    MalformedJson(String),
    SchemaVersionMismatch {
        found: Option<u32>,
        expected: u32,
    },
    ModelIdMismatch {
        found: String,
        expected: &'static str,
    },
    RevisionMismatch {
        found: String,
        expected: &'static str,
    },
    SourceShaMismatch {
        found: String,
        expected: String,
    },
    IncompletePageCoverage {
        found_pages: Vec<u32>,
        expected_pages: u32,
    },
}

impl std::fmt::Display for RegionsValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadFailed(error) => write!(f, "unreadable regions file: {error}"),
            Self::MalformedJson(error) => write!(f, "malformed regions JSON: {error}"),
            Self::SchemaVersionMismatch { found, expected } => {
                write!(
                    f,
                    "regions schema_version mismatch: found {found:?}, expected {expected}"
                )
            }
            Self::ModelIdMismatch { found, expected } => {
                write!(
                    f,
                    "regions model_id mismatch: found {found:?}, expected {expected:?}"
                )
            }
            Self::RevisionMismatch { found, expected } => {
                write!(
                    f,
                    "regions revision mismatch: found {found:?}, expected {expected:?}"
                )
            }
            Self::SourceShaMismatch { found, expected } => {
                write!(
                    f,
                    "regions source_pdf_sha256 mismatch: found {found:?}, expected {expected:?}"
                )
            }
            Self::IncompletePageCoverage {
                found_pages,
                expected_pages,
            } => write!(
                f,
                "regions page coverage incomplete: found {found_pages:?}, expected 1..={expected_pages}"
            ),
        }
    }
}

/// Parsed sidecar: regions per page + the recorded provenance.
type ParsedRegions = (
    std::collections::BTreeMap<u32, Vec<DetectedRegion>>,
    Option<u32>,
    String,
    String,
    String,
    Vec<u32>,
);

#[derive(Debug, Deserialize)]
struct RegionsFile {
    #[serde(default)]
    schema_version: Option<u32>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    revision: Option<String>,
    /// M4.2 RBLK-1: sha256 of the SOURCE PDF the sidecar was generated from
    /// (legacy sidecars predate the field and deserialize as empty).
    #[serde(default)]
    source_pdf_sha256: Option<String>,
    #[serde(default)]
    pages: Vec<PageEntry>,
}

#[derive(Debug, Deserialize)]
struct PageEntry {
    page: u32,
    #[serde(default)]
    regions: Vec<RegionEntry>,
}

#[derive(Debug, Deserialize)]
struct RegionEntry {
    class: String,
    index_in_class: usize,
    bbox_px: [f64; 4],
    #[serde(default)]
    conf: f64,
}

/// Port consumed by the reread orchestration (R2.4). `regions_for_page`
/// returns regions in provider (file) order — the pairing verdict owns
/// ordering decisions; the provider never re-sorts.
pub trait RegionProvider {
    fn regions_for_page(&mut self, page: u32) -> Vec<DetectedRegion>;
}

/// File-backed provider. Constructed from the per-document regions file;
/// any read/parse problem degrades to an empty provider (scan never fails).
pub struct FileRegionProvider {
    pages: std::collections::BTreeMap<u32, Vec<DetectedRegion>>,
    /// Provenance recorded in the sidecar (empty when the file predates the
    /// provenance fields or the file is absent — the provider is empty then).
    layout_id: String,
    layout_revision: String,
    source_pdf_sha256: String,
    page_list: Vec<u32>,
}

impl FileRegionProvider {
    /// Reads the regions file. Missing or malformed file => empty provider
    /// (degradation, never an error — plan R2.1 frozen semantics).
    #[must_use]
    pub fn open(path: impl AsRef<std::path::Path>) -> Self {
        match Self::parse(path.as_ref()) {
            Ok((pages, _schema, layout_id, layout_revision, source_pdf_sha256, page_list)) => {
                Self {
                    pages,
                    layout_id,
                    layout_revision,
                    source_pdf_sha256,
                    page_list,
                }
            }
            Err(_) => Self::empty(),
        }
    }

    /// Strict route-A validation (M4.3 review BLOCK-2): verifies readable JSON,
    /// `schema_version == 1`, frozen layout `model_id` & `revision`, exact
    /// `source_pdf_sha256` match, and complete 1..=expected_page_count coverage
    /// without duplicates or out-of-range pages.
    ///
    /// # Errors
    /// Returns a structured [`RegionsValidationError`] on any mismatch or
    /// corruption so auto-regions can regenerate and explicit `on` can hard-error.
    pub fn open_validated(
        path: impl AsRef<std::path::Path>,
        expected_source_sha256: &str,
        expected_page_count: u32,
    ) -> Result<Self, RegionsValidationError> {
        let (pages, schema_version, layout_id, layout_revision, source_pdf_sha256, page_list) =
            Self::parse_checked(path.as_ref())?;
        if schema_version != Some(REGIONS_SCHEMA_VERSION) {
            return Err(RegionsValidationError::SchemaVersionMismatch {
                found: schema_version,
                expected: REGIONS_SCHEMA_VERSION,
            });
        }
        if layout_id != ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID {
            return Err(RegionsValidationError::ModelIdMismatch {
                found: layout_id,
                expected: ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID,
            });
        }
        if layout_revision != ocrx_models::layout::PADDLE_LAYOUT_REVISION {
            return Err(RegionsValidationError::RevisionMismatch {
                found: layout_revision,
                expected: ocrx_models::layout::PADDLE_LAYOUT_REVISION,
            });
        }
        if expected_source_sha256.is_empty() || source_pdf_sha256 != expected_source_sha256 {
            return Err(RegionsValidationError::SourceShaMismatch {
                found: source_pdf_sha256,
                expected: expected_source_sha256.to_owned(),
            });
        }
        let expected_len = usize::try_from(expected_page_count).unwrap_or(usize::MAX);
        let full_coverage = expected_page_count > 0
            && page_list.len() == expected_len
            && pages.len() == expected_len
            && pages.keys().copied().eq(1..=expected_page_count);
        if !full_coverage {
            return Err(RegionsValidationError::IncompletePageCoverage {
                found_pages: page_list,
                expected_pages: expected_page_count,
            });
        }
        Ok(Self {
            pages,
            layout_id,
            layout_revision,
            source_pdf_sha256,
            page_list,
        })
    }

    /// The provenance-free empty provider (frozen degradation shape).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            pages: std::collections::BTreeMap::new(),
            layout_id: String::new(),
            layout_revision: String::new(),
            source_pdf_sha256: String::new(),
            page_list: Vec::new(),
        }
    }

    /// SHA-256 identity of a specific resolved regions file ("" if unreadable).
    #[must_use]
    pub fn regions_file_identity_at(path: impl AsRef<std::path::Path>) -> String {
        match std::fs::read(path.as_ref()) {
            Ok(bytes) => ocrx_primitives::sha256(&bytes),
            Err(_) => String::new(),
        }
    }

    /// M4.2 BLOCK-1: the identity of the regions file THIS document would
    /// consume (sha256 over its bytes; "" when the file is absent — the
    /// provider itself degrades to empty). Folds into the compatibility
    /// identity so swapping/regenerating regions invalidates reread
    /// products, and so a mis-passed regions file is auditable in the
    /// checkpoint.
    #[must_use]
    pub fn regions_file_identity(root: impl AsRef<std::path::Path>, stem: &str) -> String {
        let root = root.as_ref();
        let path = if root.is_dir() {
            root.join(format!("{stem}.regions.json"))
        } else {
            root.to_path_buf()
        };
        Self::regions_file_identity_at(path)
    }

    /// R3 orchestrated form: `root` is a REGIONS DIRECTORY — the document's
    /// file is `<root>/<input stem>.regions.json` (the sidecar writes one
    /// file per PDF). A FILE path keeps the single-document form. Both
    /// degrade to empty on any read problem.
    #[must_use]
    pub fn for_document(root: impl AsRef<std::path::Path>, input_stem: &str) -> Self {
        let root = root.as_ref();
        let path = if root.is_dir() {
            root.join(format!("{input_stem}.regions.json"))
        } else {
            root.to_path_buf()
        };
        Self::open(path)
    }

    fn parse(path: &std::path::Path) -> std::io::Result<ParsedRegions> {
        Self::parse_checked(path).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
        })
    }

    fn parse_checked(path: &std::path::Path) -> Result<ParsedRegions, RegionsValidationError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| RegionsValidationError::ReadFailed(error.to_string()))?;
        let file: RegionsFile = serde_json::from_str(&text)
            .map_err(|error| RegionsValidationError::MalformedJson(error.to_string()))?;
        let schema_version = file.schema_version;
        let layout_id = file.model_id.unwrap_or_default();
        let layout_revision = file.revision.unwrap_or_default();
        let source_pdf_sha256 = file.source_pdf_sha256.unwrap_or_default();
        let mut pages = std::collections::BTreeMap::new();
        let mut page_list = Vec::new();
        for entry in file.pages {
            let regions: Vec<DetectedRegion> = entry
                .regions
                .into_iter()
                .filter_map(|r| match r.class.as_str() {
                    "table" => Some(DetectedRegion {
                        class: RegionClass::Table,
                        index_in_class: r.index_in_class,
                        bbox: r.bbox_px.into(),
                        conf: r.conf,
                    }),
                    _ => None, // other classes are outside this plan's scope
                })
                .collect();
            pages.insert(entry.page, regions);
            page_list.push(entry.page);
        }
        Ok((
            pages,
            schema_version,
            layout_id,
            layout_revision,
            source_pdf_sha256,
            page_list,
        ))
    }

    /// M4.2 BLOCK-1/RBLK-1: the sidecar's recorded layout identity — the
    /// caller validates it against the frozen layout model before the
    /// provider's regions are consumed.
    #[must_use]
    pub fn layout_id(&self) -> &str {
        &self.layout_id
    }

    #[must_use]
    pub fn layout_revision(&self) -> &str {
        &self.layout_revision
    }

    /// The sidecar's page numbers (source order; for coverage validation).
    #[must_use]
    pub fn page_list(&self) -> &[u32] {
        &self.page_list
    }

    /// M4.2 RBLK-1: the SOURCE PDF's sha256 as recorded by the sidecar
    /// ("" = legacy sidecar without the binding).
    #[must_use]
    pub fn source_pdf_sha256(&self) -> &str {
        &self.source_pdf_sha256
    }
}

impl RegionProvider for FileRegionProvider {
    fn regions_for_page(&mut self, page: u32) -> Vec<DetectedRegion> {
        self.pages.get(&page).cloned().unwrap_or_default()
    }
}

/// Always-empty provider: the degradation shape (and the off-flag shape —
/// R2.6 wires the off switch to this).
#[derive(Debug, Default)]
pub struct EmptyRegionProvider;

impl RegionProvider for EmptyRegionProvider {
    fn regions_for_page(&mut self, _page: u32) -> Vec<DetectedRegion> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn file_provider_maps_table_regions_to_detected_regions() {
        let dir = std::env::temp_dir().join(format!("ocrx-regprov-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = write_file(
            &dir,
            "regions.json",
            r#"{"schema_version":1,"model_id":"pp-doclayout-v2","revision":"r1","pages":[
                {"page":1,"regions":[
                    {"class":"table","index_in_class":0,"bbox_px":[10,20,300,400],"conf":0.95},
                    {"class":"formula","index_in_class":0,"bbox_px":[5,5,50,60],"conf":0.9},
                    {"class":"table","index_in_class":1,"bbox_px":[10,500,300,800],"conf":0.88}]},
                {"page":2,"regions":[]}]}"#,
        );
        let mut provider = FileRegionProvider::open(&path);
        let regions = provider.regions_for_page(1);
        assert_eq!(regions.len(), 2, "non-table classes dropped");
        // file order preserved (provider never re-sorts; pairing owns order)
        assert_eq!(regions[0].index_in_class, 0);
        assert_eq!(regions[0].class, RegionClass::Table);
        assert_eq!(regions[0].bbox, (10.0, 20.0, 300.0, 400.0));
        assert_eq!(regions[1].index_in_class, 1);
        // page 2 has an entry with no regions -> empty
        assert!(provider.regions_for_page(2).is_empty());
        // unknown page -> empty (degradation)
        assert!(provider.regions_for_page(99).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn for_document_resolves_the_stem_under_a_regions_root() {
        let dir = std::env::temp_dir().join(format!("ocrx-regprov-root-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_file(
            &dir,
            "my-doc.regions.json",
            r#"{"schema_version":1,"model_id":"pp-doclayout-v2","revision":"r1","pages":[
                {"page":1,"regions":[{"class":"table","index_in_class":0,"bbox_px":[1,2,3,4],"conf":0.9}]}]}"#,
        );
        let mut provider = FileRegionProvider::for_document(&dir, "my-doc");
        assert_eq!(provider.regions_for_page(1).len(), 1);
        // Unknown stem / missing file degrade to empty.
        let mut missing = FileRegionProvider::for_document(&dir, "other-doc");
        assert!(missing.regions_for_page(1).is_empty());
        // FILE form still works (single-document invocation).
        let file = dir.join("my-doc.regions.json");
        let mut direct = FileRegionProvider::for_document(&file, "ignored");
        assert_eq!(direct.regions_for_page(1).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_malformed_file_degrades_to_empty() {
        let mut missing = FileRegionProvider::open(
            std::env::temp_dir().join(format!("ocrx-regprov-missing-{}", std::process::id())),
        );
        assert!(missing.regions_for_page(1).is_empty());
        let dir = std::env::temp_dir().join(format!("ocrx-regprov-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = write_file(&dir, "broken.json", "{not json at all");
        let mut malformed = FileRegionProvider::open(&path);
        assert!(malformed.regions_for_page(1).is_empty());
        assert!(EmptyRegionProvider.regions_for_page(1).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M4.3 review 2026-12-02 BLOCK-2: strict cache validation ----------

    fn valid_regions_file(dir: &std::path::Path, page_count: u32, sha: &str) -> std::path::PathBuf {
        let pages: Vec<String> = (1..=page_count)
            .map(|page| {
                format!(
                    r#"{{"page":{page},"regions":[{{"class":"table","index_in_class":0,"bbox_px":[1,2,3,4],"conf":0.9}}]}}"#
                )
            })
            .collect();
        let json = format!(
            r#"{{"schema_version":1,"model_id":"{}","revision":"{}","source_pdf_sha256":"{sha}","pages":[{}]}}"#,
            ocrx_models::layout::PADDLE_LAYOUT_MODEL_ID,
            ocrx_models::layout::PADDLE_LAYOUT_REVISION,
            pages.join(","),
        );
        write_file(dir, "valid.regions.json", &json)
    }

    #[test]
    fn open_validated_accepts_a_complete_fresh_cache() {
        let dir = std::env::temp_dir().join(format!("ocrx-regprov-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = valid_regions_file(&dir, 2, "sha-a");
        assert!(FileRegionProvider::open_validated(&path, "sha-a", 2).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_validated_rejects_every_stale_or_damaged_shape() {
        let dir = std::env::temp_dir().join(format!("ocrx-regprov-bad2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Truncated / corrupt JSON.
        let truncated = write_file(&dir, "trunc.regions.json", r#"{"schema_version":1,"mod"#);
        assert!(matches!(
            FileRegionProvider::open_validated(&truncated, "sha-a", 1),
            Err(RegionsValidationError::MalformedJson(_))
        ));
        // Missing file.
        let missing = dir.join("absent.regions.json");
        assert!(matches!(
            FileRegionProvider::open_validated(&missing, "sha-a", 1),
            Err(RegionsValidationError::ReadFailed(_))
        ));
        // PDF content changed under the same filename (source sha mismatch).
        let stale_source = valid_regions_file(&dir, 1, "sha-old");
        assert!(matches!(
            FileRegionProvider::open_validated(&stale_source, "sha-new", 1),
            Err(RegionsValidationError::SourceShaMismatch { .. })
        ));
        // Foreign schema/model/revision.
        let foreign = write_file(
            &dir,
            "foreign.regions.json",
            r#"{"schema_version":2,"model_id":"other","revision":"x","source_pdf_sha256":"sha-a","pages":[{"page":1,"regions":[]}]}"#,
        );
        assert!(matches!(
            FileRegionProvider::open_validated(&foreign, "sha-a", 1),
            Err(RegionsValidationError::SchemaVersionMismatch { .. })
        ));
        // Incomplete page coverage (pages 1 of 2).
        let partial = valid_regions_file(&dir, 1, "sha-a");
        assert!(matches!(
            FileRegionProvider::open_validated(&partial, "sha-a", 2),
            Err(RegionsValidationError::IncompletePageCoverage { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
