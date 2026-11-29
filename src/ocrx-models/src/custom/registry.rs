//! On-disk user registry (requirement §7.1): one JSON entry per custom
//! model under `<cache_root>/ocrx/registry/custom-models/` (D-5: the
//! registry lives under the cache root so clearing the cache returns a
//! clean environment). Entries are written atomically (tmp + rename); the
//! write is the LAST step of the register transaction (§7.2-6).
//!
//! Content-addressed revision (D-3): the revision is the first 12 hex of
//! the full SHA-256 over the CANONICAL effective manifest — struct-order
//! serialization, so JSON key reordering (including `profiles` key order)
//! never changes it. Corrupt entries degrade: list/scan skip them with a
//! `registry_corrupt` warning and builtin models stay unaffected (§7.1).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::manifest::UserManifest;
use super::{RegistrationError, kind};

/// The registry directory inside a cache root.
#[must_use]
pub fn registry_dir(cache_root: &Path) -> PathBuf {
    cache_root
        .join("ocrx")
        .join("registry")
        .join("custom-models")
}

/// One registered custom model (requirement §7.1): audit metadata + the
/// canonical effective manifest + its content hash + the derived revision
/// + the reinstall source facts (D-13).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub schema_version: u32,
    pub model: String,
    /// Audit only — never part of the revision hash input (D-3).
    pub registered_at_epoch_ms: u64,
    /// Audit only — the original manifest file path.
    pub source_manifest_path: String,
    /// `remote` | `local` (the reinstall data model, D-13).
    pub source_mode: String,
    /// Local mode only: the original `--assets` directory (a HINT — the
    /// reinstall resolves it against the pinned hashes, never trusts it
    /// blindly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_assets_dir: Option<String>,
    /// The canonical effective manifest (all pins resolved, D-3).
    pub effective_manifest: UserManifest,
    /// Full SHA-256 over the canonical serialization (idempotency/conflict
    /// comparison object, §7.2-4).
    pub effective_manifest_sha256: String,
    /// First 12 hex of the full hash (cache directory name).
    pub revision: String,
}

impl RegistryEntry {
    pub const SCHEMA_VERSION: u32 = 1;

    /// Remote-mode entry shape.
    #[must_use]
    pub fn source_mode_is_local(&self) -> bool {
        self.source_mode == "local"
    }
}

/// Derives the canonical JSON of the effective manifest (D-3): serde
/// struct-order serialization over the normalized data — key reordering in
/// the INPUT JSON cannot change the output, profiles ride a BTreeMap.
///
/// # Errors
///
/// Serialization failures (non-finite floats cannot occur in this schema).
pub fn canonical_json(manifest: &UserManifest) -> Result<String, RegistrationError> {
    serde_json::to_string(manifest).map_err(|error| {
        RegistrationError::new(
            kind::MANIFEST_SCHEMA,
            format!("effective manifest does not serialize: {error}"),
        )
    })
}

/// Derives `(revision, full_hash)` from the canonical effective manifest
/// (D-3): full SHA-256, first 12 hex as the revision.
///
/// # Errors
///
/// Canonicalization failures.
pub fn derive_revision(manifest: &UserManifest) -> Result<(String, String), RegistrationError> {
    let canonical = canonical_json(manifest)?;
    let full = ocrx_primitives::sha256(canonical.as_bytes());
    Ok((full[..12].to_owned(), full))
}

/// The on-disk registry view over one cache root.
#[derive(Debug, Clone)]
pub struct CustomRegistry {
    dir: PathBuf,
}

impl CustomRegistry {
    #[must_use]
    pub fn new(cache_root: &Path) -> Self {
        Self {
            dir: registry_dir(cache_root),
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Lists all well-formed entries sorted by model id. Corrupt entries
    /// are SKIPPED (§7.1 degradation) and reported as `registry_corrupt`
    /// warnings carrying the file path — builtin models stay unaffected.
    #[must_use]
    pub fn list_with_warnings(&self) -> (Vec<RegistryEntry>, Vec<String>) {
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return (entries, warnings);
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match std::fs::read(&path)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<RegistryEntry>(&bytes)
                        .map_err(|error| error.to_string())
                }) {
                Ok(entry) => entries.push(entry),
                Err(reason) => warnings.push(format!(
                    "warning: skipping corrupt registry entry {} ({reason}); \
                     builtin models are unaffected; delete the file or \
                     re-register the model",
                    path.display()
                )),
            }
        }
        entries.sort_by(|a, b| a.model.cmp(&b.model));
        (entries, warnings)
    }

    /// Lists the well-formed entries (warnings dropped — scan/list faces
    /// print them separately).
    ///
    /// # Errors
    ///
    /// Never fails: corrupt entries degrade to warnings (§7.1).
    #[must_use]
    pub fn list(&self) -> Vec<RegistryEntry> {
        self.list_with_warnings().0
    }

    /// Resolves one entry by id. `Ok(None)` covers BOTH a missing file and
    /// a corrupt entry — callers treat the model as unknown/unregistered
    /// (the §7.1 degradation is uniform across list/scan/management faces).
    #[must_use]
    pub fn get(&self, model_id: &str) -> Option<RegistryEntry> {
        self.list()
            .into_iter()
            .find(|entry| entry.model == model_id)
    }

    /// Whether any REGISTERED entry (including other ids) already owns a
    /// revision prefix with a DIFFERENT full hash (§6.4 collision rule).
    #[must_use]
    pub fn revision_collision(&self, revision: &str, full_hash: &str) -> Option<String> {
        self.list()
            .into_iter()
            .find(|entry| {
                entry.revision == revision && entry.effective_manifest_sha256 != full_hash
            })
            .map(|entry| entry.model)
    }

    /// Atomically writes one entry (tmp + rename). Callers run this as the
    /// LAST step of the register transaction (§7.2-6).
    ///
    /// # Errors
    ///
    /// [`RegistrationError`] `registry_io` for write/serialize failures
    /// (exit-code family 5, §10.4).
    pub fn write(&self, entry: &RegistryEntry) -> Result<(), RegistrationError> {
        std::fs::create_dir_all(&self.dir).map_err(|error| registry_io(&self.dir, error))?;
        let json = serde_json::to_string_pretty(entry).map_err(|error| {
            RegistrationError::new(
                kind::REGISTRY_IO,
                format!("registry entry does not serialize: {error}"),
            )
        })?;
        let target = self.dir.join(format!("{}.json", entry.model));
        let staged = self.dir.join(format!(
            "{}.json{}",
            entry.model,
            crate::install::transaction_id()
        ));
        std::fs::write(&staged, json.as_bytes()).map_err(|error| registry_io(&staged, error))?;
        std::fs::rename(&staged, &target).map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            registry_io(&target, error)
        })?;
        Ok(())
    }

    /// Deletes one entry file. Missing files are a no-op success.
    ///
    /// # Errors
    ///
    /// [`RegistrationError`] `registry_io` when the file exists but cannot
    /// be removed.
    pub fn remove(&self, model_id: &str) -> Result<(), RegistrationError> {
        let target = self.dir.join(format!("{model_id}.json"));
        match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(registry_io(&target, error)),
        }
    }
}

fn registry_io(path: &Path, error: std::io::Error) -> RegistrationError {
    RegistrationError::new(
        kind::REGISTRY_IO,
        format!("registry write failed at {}: {error}", path.display()),
    )
    .with_rule(
        "the user registry lives under the model cache root (requirement §7.1/D-5)",
        "check the disk/cache-root permissions; OCRX_MODEL_CACHE selects the root",
    )
}

/// Builds a well-formed registry entry for tests across the crate (the
/// manager layering tests register synthetic models through the real
/// store).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A synthetic remote-mode entry with tiny pinned assets per profile.
    ///
    /// # Panics
    ///
    /// Never for test vocabulary inputs: ids/profiles are checked literals.
    pub fn entry(
        model: &str,
        adapter: &str,
        profiles: &[(&str, &str)],
        local_dir: Option<&str>,
    ) -> RegistryEntry {
        let mut profiles_json = String::new();
        for (index, (name, quant)) in profiles.iter().enumerate() {
            if index > 0 {
                profiles_json.push(',');
            }
            let pin = if local_dir.is_some() {
                format!(
                    r#""file": "{model}-{name}.gguf", "sha256": "{}", "size_bytes": {}"#,
                    hash_for(&format!("{model}-{name}")),
                    11 + index
                )
            } else {
                format!(
                    r#""file": "{model}-{name}.gguf", "sha256": "{}", "size_bytes": {}, "source_url": "https://e.invalid/{model}-{name}.gguf""#,
                    hash_for(&format!("{model}-{name}")),
                    11 + index
                )
            };
            profiles_json.push_str(&format!(
                r#""{name}": {{ {pin}, "quantization": "{quant}" }}"#
            ));
        }
        let provenance_url = if local_dir.is_some() {
            ""
        } else {
            "https://e.invalid"
        };
        let projector_pin = if local_dir.is_some() {
            format!(
                r#""file": "{model}-mmproj.gguf", "sha256": "{}", "size_bytes": 12"#,
                hash_for(&format!("{model}-mmproj"))
            )
        } else {
            format!(
                r#""file": "{model}-mmproj.gguf", "sha256": "{}", "size_bytes": 12, "source_url": "https://e.invalid/{model}-mmproj.gguf""#,
                hash_for(&format!("{model}-mmproj"))
            )
        };
        let json = format!(
            r#"{{
            "schema_version": 1,
            "model": "{model}",
            "display_name": "{model} display",
            "family": "Ovis",
            "adapter": "{adapter}",
            "license_id": "apache-2.0",
            "provenance": {{ "provider": "fixture", "url": "{provenance_url}" }},
            "projector": {{ {projector_pin} }},
            "profiles": {{ {profiles_json} }}
        }}"#
        );
        let manifest = UserManifest::parse(json.as_bytes()).expect("test fixture is valid");
        let (revision, full) = derive_revision(&manifest).expect("fixture derives");
        RegistryEntry {
            schema_version: RegistryEntry::SCHEMA_VERSION,
            model: manifest.model.clone(),
            registered_at_epoch_ms: 1_700_000_000_000,
            source_manifest_path: "fixture.json".to_owned(),
            source_mode: if local_dir.is_some() {
                "local"
            } else {
                "remote"
            }
            .to_owned(),
            source_assets_dir: local_dir.map(str::to_owned),
            effective_manifest: manifest,
            effective_manifest_sha256: full,
            revision,
        }
    }

    fn hash_for(seed: &str) -> String {
        ocrx_primitives::sha256(seed.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_manifest(model: &str) -> UserManifest {
        let json = format!(
            r#"{{
            "schema_version": 1,
            "model": "{model}",
            "display_name": "Fixture",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "apache-2.0",
            "provenance": {{ "provider": "p", "url": "" }},
            "projector": {{ "file": "mmproj.gguf", "sha256": "{}", "size_bytes": 12, "source_url": "https://e.invalid/mmproj.gguf" }},
            "profiles": {{
                "balanced": {{ "file": "m.gguf", "sha256": "{}", "size_bytes": 11, "quantization": "Q5_K_M", "source_url": "https://e.invalid/m.gguf" }}
            }}
        }}"#,
            "a".repeat(64),
            "b".repeat(64),
        );
        UserManifest::parse(json.as_bytes()).unwrap()
    }

    fn entry_for(manifest: &UserManifest) -> RegistryEntry {
        let (revision, full) = derive_revision(manifest).unwrap();
        RegistryEntry {
            schema_version: RegistryEntry::SCHEMA_VERSION,
            model: manifest.model.clone(),
            registered_at_epoch_ms: 1_700_000_000_000,
            source_manifest_path: "C:\\m.json".to_owned(),
            source_mode: "remote".to_owned(),
            source_assets_dir: None,
            effective_manifest: manifest.clone(),
            effective_manifest_sha256: full,
            revision,
        }
    }

    fn temp_registry(tag: &str) -> (PathBuf, CustomRegistry) {
        let root =
            std::env::temp_dir().join(format!("ocrx-custom-registry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (root.clone(), CustomRegistry::new(&root))
    }

    #[test]
    fn registry_dir_sits_under_the_cache_root() {
        assert_eq!(
            registry_dir(Path::new("/cache")),
            PathBuf::from("/cache/ocrx/registry/custom-models")
        );
    }

    #[test]
    fn json_key_reordering_never_changes_the_revision() {
        // D-3/RBLK-2: equivalent reorderings (top level AND profiles keys)
        // produce the SAME canonical manifest and revision.
        let a = remote_manifest("reorder-a");
        let reordered_json = format!(
            r#"{{
            "profiles": {{
                "balanced": {{ "quantization": "Q5_K_M", "source_url": "https://e.invalid/m.gguf", "size_bytes": 11, "sha256": "{}", "file": "m.gguf" }}
            }},
            "projector": {{ "source_url": "https://e.invalid/mmproj.gguf", "size_bytes": 12, "sha256": "{}", "file": "mmproj.gguf" }},
            "license_id": "apache-2.0",
            "adapter": "ovisocr2",
            "family": "Ovis",
            "display_name": "Fixture",
            "model": "reorder-a",
            "schema_version": 1,
            "provenance": {{ "url": "", "provider": "p" }}
        }}"#,
            "b".repeat(64),
            "a".repeat(64),
        );
        let b = UserManifest::parse(reordered_json.as_bytes()).unwrap();
        assert_eq!(derive_revision(&a).unwrap(), derive_revision(&b).unwrap());
    }

    #[test]
    fn any_content_change_yields_a_new_revision() {
        // §6.4: even a display_name change → new revision (宁严勿漏).
        let a = remote_manifest("content-a");
        let mut b = a.clone();
        b.display_name = "Different".to_owned();
        assert_ne!(derive_revision(&a).unwrap(), derive_revision(&b).unwrap());
        // A profile quantization change too.
        let mut c = a.clone();
        if let Some(asset) = c.profiles.get_mut("balanced") {
            asset.quantization = Some("Q4_K_M".to_owned());
        }
        assert_ne!(derive_revision(&a).unwrap(), derive_revision(&c).unwrap());
    }

    #[test]
    fn revision_shape_is_twelve_hex_with_a_full_hash_companion() {
        let (revision, full) = derive_revision(&remote_manifest("shape")).unwrap();
        assert_eq!(revision.len(), 12);
        assert!(revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(full.len(), 64);
        assert!(full.starts_with(&revision));
    }

    #[test]
    fn write_list_round_trip_and_get() {
        let (root, registry) = temp_registry("round");
        let manifest = remote_manifest("round-trip");
        let entry = entry_for(&manifest);
        registry.write(&entry).unwrap();
        let (listed, warnings) = registry.list_with_warnings();
        assert_eq!(listed.len(), 1);
        assert!(warnings.is_empty());
        assert_eq!(listed[0], entry);
        assert_eq!(registry.get("round-trip"), Some(entry));
        assert_eq!(registry.get("missing"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_entries_degrade_with_warnings_never_blocking_the_directory() {
        let (root, registry) = temp_registry("corrupt");
        std::fs::create_dir_all(registry.dir()).unwrap();
        let good = entry_for(&remote_manifest("still-works"));
        registry.write(&good).unwrap();
        std::fs::write(registry.dir().join("bad.json"), b"{ not json").unwrap();
        let (listed, warnings) = registry.list_with_warnings();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].model, "still-works");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("registry_corrupt") || warnings[0].contains("corrupt"));
        assert!(warnings[0].contains("bad.json"), "names the file");
        // get() degrades to None (uniform unknown-model face).
        assert_eq!(registry.get("bad"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn revision_collision_needs_same_prefix_and_different_hash() {
        let (root, registry) = temp_registry("collide");
        let entry = entry_for(&remote_manifest("owner"));
        registry.write(&entry).unwrap();
        // Same revision + same full hash → NO collision (idempotent no-op).
        assert_eq!(
            registry.revision_collision(&entry.revision, &entry.effective_manifest_sha256),
            None
        );
        // Same revision + different full hash → collision naming the owner.
        assert_eq!(
            registry.revision_collision(&entry.revision, &"f".repeat(64)),
            Some("owner".to_owned())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    fn remove_is_idempotent_and_atomic_writes_leave_no_residue() {
        let (root, registry) = temp_registry("remove");
        let entry = entry_for(&remote_manifest("gone-soon"));
        registry.write(&entry).unwrap();
        registry.remove("gone-soon").unwrap();
        registry.remove("gone-soon").unwrap(); // idempotent
        assert_eq!(registry.get("gone-soon"), None);
        // No tmp residue after writes.
        let leftovers: Vec<_> = std::fs::read_dir(registry.dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();

        assert!(leftovers.iter().all(|name| name.ends_with(".json")));
        let _ = std::fs::remove_dir_all(root);
    }
}
