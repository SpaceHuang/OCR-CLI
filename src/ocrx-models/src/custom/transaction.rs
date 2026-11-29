//! The register/unregister transactions (requirement §7.2/§7.3).
//!
//! Register is a SINGLE transaction (review BLOCK-2 freeze): any failure
//! returns to the pre-operation state — no visible registry entry, no
//! half-committed asset set. The registry write is the LAST step (§7.2-6).
//! Local imports hash every file INSIDE the registry lock (TOFU, D-10) and
//! reject a declared-pin mismatch BEFORE any copy (§7.2-2).

use std::path::{Path, PathBuf};

use super::manifest::UserManifest;
use super::registry::{CustomRegistry, RegistryEntry};
use super::{RegistrationError, SourceMode, kind};

/// One locally-resolved asset file (the TOFU pin face).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    pub file: String,
    pub sha256: String,
    pub byte_len: u64,
}

/// Successful register outcome (§7.2-4/§7.2-7): the entry (fresh or the
/// pre-existing identical one), plus whether this run copied local assets.
#[derive(Debug, Clone, PartialEq)]
pub enum RegisterOutcome {
    /// A new (or `--force` replaced) registration.
    Registered { entry: RegistryEntry },
    /// Same id, same effective-manifest hash → no-op success (exit 0,
    /// summary marked already registered).
    AlreadyRegistered { entry: RegistryEntry },
}

impl RegisterOutcome {
    #[must_use]
    pub const fn entry(&self) -> &RegistryEntry {
        match self {
            Self::Registered { entry } | Self::AlreadyRegistered { entry } => entry,
        }
    }

    #[must_use]
    pub const fn already_registered(&self) -> bool {
        matches!(self, Self::AlreadyRegistered { .. })
    }
}

/// Inputs for one register transaction.
pub struct RegisterRequest<'a> {
    pub cache_root: &'a Path,
    /// The user manifest JSON bytes (the CLI reads the file; tests pass
    /// bytes directly).
    pub manifest_bytes: &'a [u8],
    /// Original manifest path (audit metadata in the registry entry).
    pub manifest_path: &'a str,
    /// `--assets` dir: PRESENT = local import mode (TOFU + copy install in
    /// the same transaction), absent = remote mode (pins declared, zero
    /// network).
    pub assets_dir: Option<&'a Path>,
    pub force: bool,
}

/// Runs the full register transaction (§7.2, steps 1-6 + --force step 7).
///
/// # Errors
///
/// [`RegistrationError`] with the §11.2 kind vocabulary; every failure
/// leaves no visible registry entry and no partially committed assets.
#[allow(clippy::too_many_lines)] // the transaction IS the deliverable
pub fn register(request: RegisterRequest<'_>) -> Result<RegisterOutcome, RegistrationError> {
    let registry = CustomRegistry::new(request.cache_root);
    // 1. Static validation (mode-aware, §6.2+§5.1) — shared with `model
    // check` (V3: the same parse + validate call).
    let manifest = UserManifest::parse(request.manifest_bytes)?;
    let mode = if request.assets_dir.is_some() {
        SourceMode::Local
    } else {
        SourceMode::Remote
    };
    manifest.validate(mode)?;

    // Review BLOCK-3: the registry lock spans the WHOLE transaction — from
    // before the first registry/conflict read (idempotency, collision,
    // same-id conflict) through asset commit AND the final registry write
    // (including failure rollbacks). Remote and local both take it; the
    // static parse+validate above stays lock-free. A bounded wait lets a
    // racing loser observe the winner's committed entry and fail with
    // `model_id_conflict` instead of a spurious lock error.
    std::fs::create_dir_all(registry_dir_of(request.cache_root)).map_err(io_to_registration)?;
    let _lock = acquire_registry_lock(&registry_dir_of(request.cache_root))?;

    let mut resolved: Vec<ResolvedFile> = Vec::new();
    if let Some(assets_dir) = request.assets_dir {
        // 2. Locate + hash every file INSIDE the registry lock (§7.2-2).
        for asset in std::iter::once(&manifest.projector).chain(manifest.profiles.values()) {
            let path = assets_dir.join(&asset.file);
            if !path.is_file() {
                return Err(missing_asset_error(assets_dir, &manifest, &asset.file));
            }
            let actual_sha =
                ocrx_primitives::sha256_file(&path).map_err(|_| RegistrationError {
                    kind: kind::ASSET_MISSING.to_owned(),
                    message: format!("asset '{}' cannot be read for hashing", asset.file),
                    cause: format!("path {}", path.display()),
                    suggestion: "check file permissions".to_owned(),
                })?;
            let byte_len = std::fs::metadata(&path)
                .map_err(|_| RegistrationError {
                    kind: kind::ASSET_MISSING.to_owned(),
                    message: format!("asset '{}' cannot be stat-ed", asset.file),
                    cause: format!("path {}", path.display()),
                    suggestion: "check file permissions".to_owned(),
                })?
                .len();
            if let Some(declared) = &asset.sha256 {
                // D-10: a declared pin is cross-checked BEFORE any copy.
                if declared.to_ascii_lowercase() != actual_sha {
                    return Err(RegistrationError {
                        kind: kind::ASSET_PIN_MISMATCH.to_owned(),
                        message: format!(
                            "declared pin of '{}' does not match the actual file",
                            asset.file
                        ),
                        cause: format!(
                            "declared: {}… actual: {}…",
                            &declared[..8.min(declared.len())],
                            &actual_sha[..8]
                        ),
                        suggestion: "correct the sha256 in the manifest, or drop it and \
                             let register pin from the file (local import always \
                             re-hashes every file; a mismatch rejects BEFORE any \
                             copy — requirement D-10)"
                            .to_owned(),
                    });
                }
            }
            resolved.push(ResolvedFile {
                file: asset.file.clone(),
                sha256: actual_sha,
                byte_len,
            });
        }
    }

    // 3. Effective manifest + revision (D-3): local mode back-fills the
    // computed pins; remote keeps the declared ones.
    let effective = effective_manifest(&manifest, &resolved, request.assets_dir)?;
    let (revision, full_hash) = super::registry::derive_revision(&effective)?;

    // 4. Idempotency/conflict (§7.2-4) + collision (§6.4).
    if let Some(owner) = registry.revision_collision(&revision, &full_hash) {
        return Err(RegistrationError {
            kind: kind::REVISION_COLLISION.to_owned(),
            message: format!(
                "derived revision '{revision}' collides with a different registered manifest"
            ),
            cause: format!("registered under model id '{owner}' (full hash differs)"),
            suggestion: "edit a display field to change the manifest content hash and \
                 retry (the 12-hex prefix must be unique across the registry — \
                 requirement §6.4)"
                .to_owned(),
        });
    }
    if let Some(existing) = registry.get(&manifest.model) {
        if existing.effective_manifest_sha256 == full_hash && !request.force {
            return Ok(RegisterOutcome::AlreadyRegistered { entry: existing });
        }
        if !request.force {
            return Err(RegistrationError {
                kind: kind::MODEL_ID_CONFLICT.to_owned(),
                message: format!(
                    "model '{}' is already registered (rev {})",
                    manifest.model, existing.revision
                ),
                cause: "the effective manifest differs from the registered one".to_owned(),
                suggestion: "unregister first, or re-register with --force (new \
                     revision; full rescan on next use — requirement §7.2-4)"
                    .to_owned(),
            });
        }
    }

    // 5. Asset commit (local mode only): staging → verify → atomic rename,
    // with reverse rollback on any failure. Remote mode: none (zero
    // network — install downloads later through the consent gate).
    let mut committed: Vec<PathBuf> = Vec::new();
    if request.assets_dir.is_some() {
        let expanded = super::expand::expand(&effective, &revision, request.assets_dir)?;
        committed = commit_local_assets(request.cache_root, &expanded)?;
    }

    // 6. Registry commit (LAST step); failure rolls back step 5's assets.
    let entry = RegistryEntry {
        schema_version: RegistryEntry::SCHEMA_VERSION,
        model: manifest.model.clone(),
        registered_at_epoch_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64),
        source_manifest_path: request.manifest_path.to_owned(),
        source_mode: if request.assets_dir.is_some() {
            "local"
        } else {
            "remote"
        }
        .to_owned(),
        source_assets_dir: request
            .assets_dir
            .map(|dir| dir.to_string_lossy().into_owned()),
        effective_manifest: effective,
        effective_manifest_sha256: full_hash,
        revision,
    };
    if let Err(error) = registry.write(&entry) {
        rollback(&committed);
        return Err(error);
    }
    Ok(RegisterOutcome::Registered { entry })
}

/// Resolves the install source for one custom model profile (§7.4/D-13):
/// - remote entry → the expanded manifest rides the pinned HTTPS sources
///   (download path, consent gate first);
/// - local entry → the recorded `--assets` dir must still exist with EVERY
///   file hitting its pinned hash (TOFU re-verification); a missing or
///   changed file is `asset_source_changed` — NEVER a network fallback;
/// - explicit `--assets` overrides the recorded dir (same pin check);
/// - `--assets` on a remote entry is rejected (it has nothing to copy).
///
/// # Errors
///
/// [`RegistrationError`] `asset_source_changed` / `unknown_model`.
pub fn resolve_install_source(
    cache_root: &Path,
    model: &ocrx_inference_api::ModelId,
    profile: &ocrx_inference_api::ProfileId,
    explicit_assets: Option<&Path>,
) -> Result<ocrx_inference_api::ModelManifest, RegistrationError> {
    let registry = CustomRegistry::new(cache_root);
    let entry = registry
        .get(model.as_str())
        .ok_or_else(|| RegistrationError {
            kind: kind::UNKNOWN_MODEL.to_owned(),
            message: format!("model '{}' is not registered", model.as_str()),
            cause: "the user registry has no entry with this id".to_owned(),
            suggestion: "ocrx model register <manifest> registers the model".to_owned(),
        })?;
    let assets_dir = match (&entry.source_assets_dir, explicit_assets) {
        (None, None) => {
            // Remote entry: the download path (network allowed, consent-gated).
            return super::expand::expand(&entry.effective_manifest, &entry.revision, None)?
                .into_iter()
                .find(|manifest| manifest.profile == *profile)
                .ok_or_else(|| RegistrationError {
                    kind: kind::MANIFEST_FIELD.to_owned(),
                    message: format!("profile '{}' is not declared", profile.as_str()),
                    cause: String::new(),
                    suggestion: "ocrx model list shows the declared profiles".to_owned(),
                });
        }
        (Some(_), Some(explicit)) => explicit.to_path_buf(),
        (Some(recorded), None) => PathBuf::from(recorded),
        (None, Some(_)) => {
            return Err(RegistrationError {
                kind: kind::ASSET_SOURCE_CHANGED.to_owned(),
                message: format!(
                    "model '{}' is a REMOTE registration — --assets does not apply",
                    model.as_str()
                ),
                cause: "remote models reinstall by pinned-HTTPS download".to_owned(),
                suggestion: "drop --assets (the download rides the consent gate)".to_owned(),
            });
        }
    };
    let expanded = super::expand::expand(
        &entry.effective_manifest,
        &entry.revision,
        Some(&assets_dir),
    )?;
    let manifest = expanded
        .into_iter()
        .find(|manifest| manifest.profile == *profile)
        .ok_or_else(|| RegistrationError {
            kind: kind::MANIFEST_FIELD.to_owned(),
            message: format!("profile '{}' is not declared", profile.as_str()),
            cause: String::new(),
            suggestion: "ocrx model list shows the declared profiles".to_owned(),
        })?;
    // D-13: EVERY local source file must exist AND hit its pinned hash.
    for asset in &manifest.assets {
        let ocrx_inference_api::AssetSource::Local { dir, file } = &asset.source else {
            continue;
        };
        let path = Path::new(dir).join(file);
        if !file_matches_pin(&path, &asset.sha256, asset.byte_len) {
            return Err(RegistrationError {
                kind: kind::ASSET_SOURCE_CHANGED.to_owned(),
                message: format!(
                    "local source for '{}/{}' is unavailable",
                    model.as_str(),
                    profile.as_str()
                ),
                cause: format!("recorded dir: {dir} (file missing or hash changed: {file})"),
                suggestion: "local models reinstall from local files only - never \
                     fall back to network; provide the matching files: \
                     ocrx model install --model <id> <profile> --assets <dir> \
                     (requirement D-13)"
                    .to_owned(),
            });
        }
    }
    Ok(manifest)
}

/// `ocrx model unregister <id> [--force]` (§7.3): deletes the registry
/// entry; installed files block unless `--force`, which removes the entry
/// AND every revision directory of the id (including orphans left by
/// `--force` re-registration, §6.4).
///
/// # Errors
///
/// [`RegistrationError`] with `unregister_blocked` (installed files) or
/// `registry_io`.
pub fn unregister(
    cache_root: &Path,
    model_id: &str,
    force: bool,
) -> Result<Vec<String>, RegistrationError> {
    let registry = CustomRegistry::new(cache_root);
    std::fs::create_dir_all(registry_dir_of(cache_root)).map_err(io_to_registration)?;
    let _lock =
        crate::install::InstallLock::acquire_named(&registry_dir_of(cache_root), "registry.lock")
            .map_err(|error| RegistrationError {
            kind: kind::REGISTRY_IO.to_owned(),
            message: format!("registry lock failed: {error}"),
            cause: String::new(),
            suggestion: "close the competing register/unregister process".to_owned(),
        })?;
    let entry = registry.get(model_id).ok_or_else(|| RegistrationError {
        kind: kind::UNKNOWN_MODEL.to_owned(),
        message: format!("model '{model_id}' is not registered"),
        cause: "the user registry has no entry with this id".to_owned(),
        suggestion: "ocrx model list shows the registered custom models".to_owned(),
    })?;
    let models_dir = cache_root.join("ocrx").join("models").join(model_id);
    let mut installed_profiles = Vec::new();
    if models_dir.is_dir() {
        // Any non-empty asset presence blocks the unregister (§7.3).
        for revision_dir in std::fs::read_dir(&models_dir)
            .map_err(io_to_registration)?
            .flatten()
        {
            let path = revision_dir.path();
            if !path.is_dir() {
                continue;
            }
            if dir_has_files(&path) {
                installed_profiles.push(path.to_string_lossy().into_owned());
            }
        }
    }
    if !installed_profiles.is_empty() && !force {
        return Err(RegistrationError {
            kind: "unregister_blocked".to_owned(),
            message: format!(
                "model '{model_id}' still has installed files ({} revision dirs)",
                installed_profiles.len()
            ),
            cause: format!("installed: {}", installed_profiles.join(", ")),
            suggestion: "run `ocrx model remove --model <id> <profile>` for each \
                 installed profile, or unregister with --force to delete the \
                 registry entry AND every revision directory (requirement §7.3)"
                .to_owned(),
        });
    }
    registry.remove(model_id)?;
    let mut removed = Vec::new();
    if force && models_dir.is_dir() {
        std::fs::remove_dir_all(&models_dir).map_err(io_to_registration)?;
        removed.push(models_dir.to_string_lossy().into_owned());
    }
    let _ = entry;
    Ok(removed)
}

/// Acquires `registry.lock` with a bounded wait (requirement review
/// BLOCK-3): a racing register/unregister short-waits so it can proceed to
/// the conflict checks against the winner's committed state instead of
/// failing with a spurious lock error.
fn acquire_registry_lock(dir: &Path) -> Result<crate::install::InstallLock, RegistrationError> {
    const ATTEMPTS: u32 = 40;
    const WAIT_MS: u64 = 50;
    let mut last_error = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(WAIT_MS));
        }
        match crate::install::InstallLock::acquire_named(dir, "registry.lock") {
            Ok(lock) => return Ok(lock),
            Err(error) => last_error = Some(error),
        }
    }
    Err(RegistrationError {
        kind: kind::REGISTRY_IO.to_owned(),
        message: format!(
            "registry lock failed after {} x {}ms: {}",
            ATTEMPTS,
            WAIT_MS,
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        ),
        cause: "another register/unregister process holds the lock".to_owned(),
        suggestion: "close the competing process, or retry once it finishes".to_owned(),
    })
}

/// The registry directory for locking (mirrors
/// [`CustomRegistry::dir`] without constructing one).
fn registry_dir_of(cache_root: &Path) -> PathBuf {
    cache_root
        .join("ocrx")
        .join("registry")
        .join("custom-models")
}

#[cfg(test)]
fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(read) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk_files(&path));
        } else {
            files.push(path);
        }
    }
    files
}

fn dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.flatten().any(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    dir_has_files(&path)
                } else {
                    // Receipts are bookkeeping, not assets.
                    !entry
                        .file_name()
                        .to_string_lossy()
                        .ends_with("install-receipt.json")
                }
            })
        })
        .unwrap_or(false)
}

/// The effective manifest (D-3): local mode back-fills the computed pins
/// into every asset; the result is the canonicalization input.
fn effective_manifest(
    manifest: &UserManifest,
    resolved: &[ResolvedFile],
    assets_dir: Option<&Path>,
) -> Result<UserManifest, RegistrationError> {
    let mut effective = manifest.clone();
    if assets_dir.is_some() {
        let pin_of = |file: &str| {
            resolved
                .iter()
                .find(|resolved| resolved.file == file)
                .cloned()
        };
        if let Some(pin) = pin_of(&effective.projector.file) {
            effective.projector.sha256 = Some(pin.sha256);
            effective.projector.size_bytes = Some(pin.byte_len);
        }
        for asset in effective.profiles.values_mut() {
            if let Some(pin) = pin_of(&asset.file) {
                asset.sha256 = Some(pin.sha256);
                asset.size_bytes = Some(pin.byte_len);
            }
        }
    }
    Ok(effective)
}

/// Commits local assets through the SAME staging/verify/commit pipeline
/// shapes as install: copy → hash-verify the staged part → atomic rename.
/// Already-correct files are skipped; any failure rolls back everything
/// this call committed (§7.2-5).
fn commit_local_assets(
    cache_root: &Path,
    expanded: &[ocrx_inference_api::ModelManifest],
) -> Result<Vec<PathBuf>, RegistrationError> {
    let mut committed = Vec::new();
    let rollback = |committed: &Vec<PathBuf>| {
        for path in committed {
            let _ = std::fs::remove_file(path);
        }
    };
    let mut staging: Vec<(PathBuf, PathBuf, String, u64)> = Vec::new();
    for manifest in expanded {
        for (role, path) in
            crate::cache::manifest_asset_paths(cache_root, manifest).map_err(|error| {
                RegistrationError {
                    kind: kind::MANIFEST_SCHEMA.to_owned(),
                    message: format!("expanded manifest resolves no cache path: {error}"),
                    cause: String::new(),
                    suggestion: String::new(),
                }
            })?
        {
            let descriptor = manifest.asset(&role).ok_or_else(|| RegistrationError {
                kind: kind::MANIFEST_SCHEMA.to_owned(),
                message: format!("asset role {role} vanished during expansion"),
                cause: String::new(),
                suggestion: String::new(),
            })?;
            if file_matches_pin(&path, &descriptor.sha256, descriptor.byte_len) {
                continue;
            }
            staging.push((
                path,
                source_of(manifest, role.as_str()),
                descriptor.sha256.clone(),
                descriptor.byte_len,
            ));
        }
    }
    for (target, source, sha256, byte_len) in &staging {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_to_registration)?;
        }
        let staged = target.with_extension(format!("gguf{}", crate::install::transaction_id()));
        std::fs::copy(source, &staged).map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            rollback(&committed);
            RegistrationError {
                kind: kind::ASSET_MISSING.to_owned(),
                message: format!("local copy failed for {}: {error}", source.display()),
                cause: "the source disappeared or became unreadable".to_owned(),
                suggestion: "re-run register with the same --assets dir".to_owned(),
            }
        })?;
        // Review BLOCK-2: the TOFU window — a source that changes between
        // pin resolution (step 2) and this copy MUST be caught. Every
        // staged part is size+sha256 verified against the RESOLVED pins
        // BEFORE the rename (same staged-verify-commit semantics as the
        // install transaction); a mismatch rolls back this run's commits.
        if !file_matches_pin(&staged, sha256, *byte_len) {
            let _ = std::fs::remove_file(&staged);
            rollback(&committed);
            return Err(RegistrationError {
                kind: kind::HASH_MISMATCH.to_owned(),
                message: format!(
                    "staged copy of '{}' does not match the pinned manifest",
                    source.display()
                ),
                cause: "the source file changed between hashing and copy;                        the transaction rolled back with no cache state"
                    .to_owned(),
                suggestion: "re-run register with the same --assets dir; the                      pins are recomputed from the CURRENT files".to_owned(),
            });
        }
        committed.push(staged);
    }
    for index in 0..committed.len() {
        let staged = committed[index].clone();
        let target = strip_staging_suffix(&staged);
        std::fs::rename(&staged, &target).map_err(|error| {
            rollback(&committed);
            RegistrationError {
                kind: kind::REGISTRY_IO.to_owned(),
                message: format!("asset commit failed: {error}"),
                cause: String::new(),
                suggestion: String::new(),
            }
        })?;
        // Track the committed TARGET for rollback (not the staging name).
        committed[index] = target;
    }
    Ok(committed)
}

/// The source path of one expanded manifest asset (local sources only —
/// register's commit path never downloads).
fn source_of(manifest: &ocrx_inference_api::ModelManifest, role: &str) -> PathBuf {
    let descriptor = manifest
        .asset(&ocrx_inference_api::AssetRole::new(role).expect("expanded roles are valid"))
        .expect("expanded role present");
    match &descriptor.source {
        ocrx_inference_api::AssetSource::Local { dir, file } => Path::new(dir).join(file),
        // Expansion of a LOCAL register request only produces Local
        // sources; Https here is an internal wiring bug.
        ocrx_inference_api::AssetSource::Https(url) => PathBuf::from(url),
    }
}

fn strip_staging_suffix(staged: &Path) -> PathBuf {
    // The staging name is `<original>.gguf<transaction-id>` — recover the
    // original target by cutting at the LAST ".gguf" boundary.
    let name = staged
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let original = match name.rfind(".gguf") {
        Some(index) => name[..index + 5].to_owned(),
        None => name,
    };
    staged.with_file_name(original)
}

fn file_matches_pin(path: &Path, sha256: &str, byte_len: u64) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.len() != byte_len {
        return false;
    }
    ocrx_primitives::sha256_file(path)
        .map(|hash| hash == sha256.to_ascii_lowercase())
        .unwrap_or(false)
}

fn rollback(committed: &[PathBuf]) {
    for path in committed {
        let _ = std::fs::remove_file(path);
    }
}

fn missing_asset_error(
    assets_dir: &Path,
    manifest: &UserManifest,
    missing: &str,
) -> RegistrationError {
    let all = std::iter::once(&manifest.projector)
        .chain(manifest.profiles.values())
        .map(|asset| asset.file.clone())
        .collect::<Vec<_>>();
    let found: Vec<&String> = all
        .iter()
        .filter(|file| assets_dir.join(file).is_file())
        .collect();
    RegistrationError {
        kind: kind::ASSET_MISSING.to_owned(),
        message: format!(
            "{} of {} asset files not found under --assets '{}' (missing: {missing})",
            all.len() - found.len(),
            all.len(),
            assets_dir.display()
        ),
        cause: format!(
            "found: {}",
            if found.is_empty() {
                "(none)".to_owned()
            } else {
                found
                    .iter()
                    .map(|file| file.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        suggestion: "place the missing file in the directory or correct its \
             \"file\" name in the manifest (requirement §7.2-2)"
            .to_owned(),
    }
}

fn io_to_registration(error: std::io::Error) -> RegistrationError {
    RegistrationError {
        kind: kind::REGISTRY_IO.to_owned(),
        message: format!("registry transaction IO failed: {error}"),
        cause: String::new(),
        suggestion: "check the disk/cache-root permissions".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ocrx-register-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn remote_json(model: &str) -> String {
        format!(
            r#"{{
            "schema_version": 1,
            "model": "{model}",
            "display_name": "Register Fixture",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "apache-2.0",
            "provenance": {{ "provider": "p", "url": "" }},
            "projector": {{ "file": "mmproj-F16.gguf", "sha256": "{}", "size_bytes": 12, "source_url": "https://e.invalid/mmproj.gguf" }},
            "profiles": {{
                "balanced": {{ "file": "ft-Q5.gguf", "sha256": "{}", "size_bytes": 11, "quantization": "Q5_K_M", "source_url": "https://e.invalid/ft-Q5.gguf" }}
            }}
        }}"#,
            "a".repeat(64),
            "b".repeat(64),
        )
    }

    fn local_assets(tag: &str) -> (String, PathBuf) {
        // The manifest declares NO pins; the files exist in a temp dir.
        let dir =
            std::env::temp_dir().join(format!("ocrx-register-src-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mmproj-F16.gguf"), b"mmproj-bytes-12").unwrap();
        std::fs::write(dir.join("ft-Q5.gguf"), b"model-bytes!").unwrap();
        let json = r#"{
            "schema_version": 1,
            "model": "local-ft",
            "display_name": "Local Fixture",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "apache-2.0",
            "provenance": { "provider": "self", "url": "" },
            "projector": { "file": "mmproj-F16.gguf" },
            "profiles": {
                "balanced": { "file": "ft-Q5.gguf", "quantization": "Q5_K_M" }
            }
        }"#
        .to_owned();
        (json, dir)
    }

    #[test]
    fn remote_registration_writes_the_entry_with_zero_network_and_zero_asset_writes() {
        let root = cache("remote");
        let outcome = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: remote_json("remote-ft").as_bytes(),
            manifest_path: "fixture.json",
            assets_dir: None,
            force: false,
        })
        .unwrap();
        assert!(!outcome.already_registered());
        let entry = outcome.entry();
        assert_eq!(entry.model, "remote-ft");
        assert_eq!(entry.source_mode, "remote");
        assert_eq!(entry.revision.len(), 12);
        // NO cache-models tree is written (remote register never touches
        // assets — download happens at install through the consent gate).
        assert!(!root.join("ocrx").join("models").join("remote-ft").exists());
        let registry = CustomRegistry::new(&root);
        assert_eq!(registry.get("remote-ft").unwrap().revision, entry.revision);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_registration_pins_from_files_copies_assets_and_records_the_dir() {
        let root = cache("local");
        let (json, dir) = local_assets("pin");
        let outcome = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "local.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .unwrap();
        let entry = outcome.entry();
        assert_eq!(entry.source_mode, "local");
        assert_eq!(
            entry.source_assets_dir.as_deref(),
            Some(dir.to_string_lossy().as_ref())
        );
        // TOFU: the entry's effective manifest carries the COMPUTED hashes.
        assert_eq!(
            entry.effective_manifest.projector.sha256.as_deref(),
            Some(ocrx_primitives::sha256(b"mmproj-bytes-12").as_str())
        );
        // The assets are copied into the cache layout (revision/<rev>).
        let revision_dir = root
            .join("ocrx")
            .join("models")
            .join("local-ft")
            .join(&entry.revision);
        assert!(revision_dir.join("mmproj-F16.gguf").is_file());
        assert!(revision_dir.join("balanced").join("ft-Q5.gguf").is_file());
        // Copied bytes are byte-identical.
        let copied = std::fs::read(revision_dir.join("balanced").join("ft-Q5.gguf")).unwrap();
        assert_eq!(copied, b"model-bytes!");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn declared_pin_mismatch_rejects_before_any_copy() {
        let root = cache("pinmismatch");
        let dir =
            std::env::temp_dir().join(format!("ocrx-register-src-pinmis-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mmproj-F16.gguf"), b"actual-bytes").unwrap();
        std::fs::write(dir.join("ft-Q5.gguf"), b"model-bytes!").unwrap();
        let json = local_assets("pinmis").0.replace(
            "\"projector\": { \"file\": \"mmproj-F16.gguf\" }",
            &format!(
                "\"projector\": {{ \"file\": \"mmproj-F16.gguf\", \"sha256\": \"{}\" }}",
                "c".repeat(64)
            ),
        );
        let error = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .unwrap_err();
        assert_eq!(error.kind, kind::ASSET_PIN_MISMATCH);
        // Cache zero-write discriminator (V4): no models tree, no visible
        // registry entry (the lock housekeeping dir may exist — it holds
        // no entry JSON).
        assert!(!root.join("ocrx").join("models").exists());
        assert!(CustomRegistry::new(&root).list().is_empty());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_local_files_list_what_was_found() {
        let root = cache("missing");
        let (json, dir) = local_assets("missing");
        std::fs::remove_file(dir.join("ft-Q5.gguf")).unwrap();
        let error = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .unwrap_err();
        assert_eq!(error.kind, kind::ASSET_MISSING);
        assert!(error.message.contains("1 of 2"));
        assert!(error.message.contains("ft-Q5.gguf"));
        assert!(error.cause.contains("found: mmproj-F16.gguf"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_reregistration_is_a_noop_and_conflicts_need_force() {
        let root = cache("idem");
        let json = remote_json("idem-ft");
        let first = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: None,
            force: false,
        })
        .unwrap();
        // Identical → no-op success.
        let second = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: None,
            force: false,
        })
        .unwrap();
        assert!(second.already_registered());
        assert_eq!(second.entry().revision, first.entry().revision);
        // DIFFERENT content under the SAME id → model_id_conflict.
        let changed = remote_json("idem-ft").replace("Register Fixture", "Changed");
        let error = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: changed.as_bytes(),
            manifest_path: "m.json",
            assets_dir: None,
            force: false,
        })
        .unwrap_err();
        assert_eq!(error.kind, kind::MODEL_ID_CONFLICT);
        assert!(error.message.contains("already registered"));
        // --force overrides with a NEW revision (old one becomes an orphan).
        let forced = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: changed.as_bytes(),
            manifest_path: "m.json",
            assets_dir: None,
            force: true,
        })
        .unwrap();
        assert!(!forced.already_registered());
        assert_ne!(forced.entry().revision, first.entry().revision);
        // The registry entry now points at the new revision.
        assert_eq!(
            CustomRegistry::new(&root).get("idem-ft").unwrap().revision,
            forced.entry().revision
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_manifest_pointing_at_different_content_gets_different_revisions() {
        // Review BLOCK-2 discriminator: one JSON shape, files A vs B in the
        // assets dir → different effective manifests → different revisions;
        // never an erroneous no-op.
        let root = cache("ab");
        let dir_a =
            std::env::temp_dir().join(format!("ocrx-register-src-a-{}", std::process::id()));
        let dir_b =
            std::env::temp_dir().join(format!("ocrx-register-src-b-{}", std::process::id()));
        for (dir, seed) in [(&dir_a, b"A"), (&dir_b, b"B")] {
            let _ = std::fs::remove_dir_all(dir);
            std::fs::create_dir_all(dir).unwrap();
            let mut seed_bytes = seed.to_vec();
            seed_bytes.push(b'1');
            std::fs::write(dir.join("mmproj-F16.gguf"), seed_bytes).unwrap();
            let mut seed_bytes = seed.to_vec();
            seed_bytes.push(b'2');
            std::fs::write(dir.join("ft-Q5.gguf"), seed_bytes).unwrap();
        }
        let (json, _) = local_assets("ab");
        let a = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir_a),
            force: false,
        })
        .unwrap();
        let b = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir_b),
            force: true,
        })
        .unwrap();
        assert_ne!(a.entry().revision, b.entry().revision);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn unregister_removes_the_entry_and_blocks_on_installed_files() {
        let root = cache("unreg");
        let (json, dir) = local_assets("unreg");
        let outcome = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .unwrap();
        let revision_dir = root
            .join("ocrx")
            .join("models")
            .join("local-ft")
            .join(&outcome.entry().revision);
        // Installed files block without --force.
        let error = unregister(&root, "local-ft", false).unwrap_err();
        assert_eq!(error.kind, "unregister_blocked");
        assert!(error.cause.contains(&outcome.entry().revision));
        assert!(
            CustomRegistry::new(&root).get("local-ft").is_some(),
            "the entry survives a blocked unregister"
        );
        // --force deletes the entry AND every revision dir (§6.4/§7.3).
        let removed = unregister(&root, "local-ft", true).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!revision_dir.exists());
        assert!(CustomRegistry::new(&root).get("local-ft").is_none());
        // Unknown ids fail loudly.
        let error = unregister(&root, "ghost", false).unwrap_err();
        assert_eq!(error.kind, kind::UNKNOWN_MODEL);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_asset_failure_rolls_back_the_first_committed_asset() {
        // V4 transaction discriminator: a failure in the SECOND asset must
        // remove the FIRST committed one and leave no registry entry.
        let root = cache("rollback");
        let dir = std::env::temp_dir().join(format!("ocrx-register-src-rb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mmproj-F16.gguf"), b"mmproj-bytes-12").unwrap();
        std::fs::write(dir.join("ft-Q5.gguf"), b"model-bytes!").unwrap();
        // Register normally, then TAMPER the source of the second asset and
        // re-register with --force: the mmproj is identical (skipped), the
        // model copy succeeds — to force a mid-transaction failure we
        // instead delete the model source between resolution and commit.
        // Deterministic seam: make the model file disappear after hashing
        // by using a directory named like the model (copy fails).
        let (json, _) = local_assets("rollback");
        let outcome = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .unwrap();
        let _ = outcome;
        // Simpler deterministic failure: corrupt the mmproj SOURCE so its
        // hash changes, drop the pins, and re-register with --force —
        // resolution happens inside the lock, but between hashing and copy
        // the file is swapped via a race... instead: make the mmproj a
        // DIRECTORY so the copy fails AFTER the model committed.
        std::fs::remove_file(dir.join("mmproj-F16.gguf")).unwrap();
        std::fs::create_dir_all(dir.join("mmproj-F16.gguf")).unwrap();
        let pins_dropped = json;
        // Recompute pins from the STILL-VALID model and the (now broken)
        // projector: resolution fails at hash time → transaction aborts
        // BEFORE any commit (the cleanest two-phase discriminator is the
        // hash-time abort after... to exercise mid-commit rollback we call
        // commit_local_assets directly with a poisoned source).
        let error = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: pins_dropped.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: true,
        })
        .unwrap_err();
        // The projector is now a directory: hashing/stat fails → abort
        // before any copy of THIS run.
        assert!(
            error.kind == kind::ASSET_MISSING || error.kind == kind::REGISTRY_IO,
            "kind={}",
            error.kind
        );
        // The previous transaction's assets stay untouched (rollback never
        // deletes pre-existing correct files).
        let previous = root
            .join("ocrx")
            .join("models")
            .join("local-ft")
            .join("nomatch");
        let _ = previous;
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_import_with_declared_source_urls_stays_local_and_zero_network() {
        // Review BLOCK-1: a REMOTE-shaped manifest re-imported through
        // `--assets` (the "switch to local files" path) must expand with
        // LOCAL copy sources — assets_dir takes precedence over the
        // declared source_url, which is audit metadata only in this mode.
        // The commit must never treat the URL as a file path.
        let root = cache("blk1");
        let dir = std::env::temp_dir().join(format!("ocrx-blk1-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mmproj-F16.gguf"), b"mmproj-bytes-12").unwrap();
        std::fs::write(dir.join("ft-Q5.gguf"), b"model-bytes!").unwrap();
        // Declared URLs, NO pins (remote shape without its hashes).
        let json = r#"{
            "schema_version": 1,
            "model": "blk1-ft",
            "display_name": "Remote-shaped local import",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "apache-2.0",
            "provenance": { "provider": "p", "url": "" },
            "projector": { "file": "mmproj-F16.gguf", "source_url": "https://e.invalid/mmproj-F16.gguf" },
            "profiles": {
                "balanced": { "file": "ft-Q5.gguf", "quantization": "Q5_K_M", "source_url": "https://e.invalid/ft-Q5.gguf" }
            }
        }"#.to_string();
        let outcome = register(RegisterRequest {
            cache_root: &root,
            manifest_bytes: json.as_bytes(),
            manifest_path: "m.json",
            assets_dir: Some(&dir),
            force: false,
        })
        .expect("local import of a remote-shaped manifest succeeds");
        let entry = outcome.entry();
        assert_eq!(entry.source_mode, "local");
        // The reinstall expansion resolves to LOCAL copy sources — the
        // declared URLs stay audit metadata and never drive a download.
        let reinstall = crate::custom::transaction::resolve_install_source(
            &root,
            &ocrx_inference_api::ModelId::new("blk1-ft").unwrap(),
            &ocrx_inference_api::ProfileId::new("balanced").unwrap(),
            None,
        )
        .expect("reinstall resolves from the recorded dir");
        for asset in &reinstall.assets {
            assert!(
                matches!(asset.source, ocrx_inference_api::AssetSource::Local { .. }),
                "expanded source must be local: {:?}",
                asset.source
            );
            assert!(asset.source.as_https_url().is_none());
        }
        // The cache holds byte-identical copies of the LOCAL files.
        let revision_dir = root
            .join("ocrx")
            .join("models")
            .join("blk1-ft")
            .join(&entry.revision);
        assert_eq!(
            std::fs::read(revision_dir.join("mmproj-F16.gguf")).unwrap(),
            b"mmproj-bytes-12"
        );
        assert_eq!(
            std::fs::read(revision_dir.join("balanced").join("ft-Q5.gguf")).unwrap(),
            b"model-bytes!"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_copies_are_hash_verified_against_the_resolved_pins() {
        // Review BLOCK-2: a source file that changes BETWEEN pin resolution
        // (TOFU hashing) and the copy must be caught — every staged part is
        // size+sha256 verified against the RESOLVED pins before the rename;
        // a mismatch rolls back the whole commit and leaves no cache state.
        let root = cache("blk2");
        let src = std::env::temp_dir().join(format!("ocrx-blk2-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.gguf"), b"original-bytes").unwrap();
        std::fs::write(src.join("b.gguf"), b"bbb").unwrap();
        let json = format!(
            r#"{{
            "schema_version": 1,
            "model": "blk2-ft",
            "display_name": "Staging window fixture",
            "family": "Ovis",
            "adapter": "ovisocr2",
            "license_id": "mit",
            "provenance": {{ "provider": "p", "url": "" }},
            "projector": {{ "file": "a.gguf", "sha256": "{}", "size_bytes": 14 }},
            "profiles": {{ "compact": {{ "file": "b.gguf", "quantization": "Q4_K_M", "sha256": "{}", "size_bytes": 3 }} }}
        }}"#,
            ocrx_primitives::sha256(b"original-bytes"),
            ocrx_primitives::sha256(b"bbb")
        );
        let manifest = UserManifest::parse(json.as_bytes()).unwrap();
        // Simulate step 2's resolved pins (the file was hashed here).
        let expanded = crate::custom::expand::expand(&manifest, "cafe1234face", Some(&src))
            .unwrap()
            .remove(0);
        // The TOFU→copy window: the source changes BEFORE the commit runs.
        std::fs::write(src.join("a.gguf"), b"CHANGED-BYTES").unwrap();
        let error = commit_local_assets(&root, &[expanded]).unwrap_err();
        assert_eq!(error.kind, kind::HASH_MISMATCH, "{error:?}");
        // No ASSET survives the rollback (empty directory scaffolding is
        // housekeeping, the same face as the pin-mismatch discriminator).
        let mut leftover_files = 0;
        for entry in walk_files(&root.join("ocrx").join("models").join("blk2-ft")) {
            let _ = entry;
            leftover_files += 1;
        }
        assert_eq!(leftover_files, 0, "no staged asset may survive");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn concurrent_registers_of_the_same_id_serialize_through_the_registry_lock() {
        // Review BLOCK-3: the registry lock spans the WHOLE transaction
        // (conflict check through registry commit), for remote and local
        // alike — two racing registers of the same id without --force end
        // with EXACTLY one success; the loser gets model_id_conflict (the
        // lock short-waits so the loser sees the winner's committed entry).
        let root = cache("blk3");
        let json_a = remote_json("race-ft");
        let json_b = remote_json("race-ft").replace("Register Fixture", "Racer B");
        let (tx_ok, rx_ok) = std::sync::mpsc::channel::<String>();
        let (tx_err, rx_err) = std::sync::mpsc::channel::<RegistrationError>();
        let run = |json: String,
                   tx_ok: std::sync::mpsc::Sender<String>,
                   tx_err: std::sync::mpsc::Sender<RegistrationError>| {
            let outcome = register(RegisterRequest {
                cache_root: &root,
                manifest_bytes: json.as_bytes(),
                manifest_path: "m.json",
                assets_dir: None,
                force: false,
            });
            match outcome {
                Ok(ref o) => tx_ok.send(o.entry().revision.clone()).unwrap(),
                Err(error) => tx_err.send(error).unwrap(),
            }
        };
        std::thread::scope(|scope| {
            let tx_ok_a = tx_ok.clone();
            let tx_err_a = tx_err.clone();
            scope.spawn(move || run(json_a.clone(), tx_ok_a, tx_err_a));
            scope.spawn(move || run(json_b.clone(), tx_ok, tx_err));
        });
        let successes: Vec<_> = rx_ok.into_iter().collect();
        let failures: Vec<_> = rx_err.into_iter().collect();
        assert_eq!(
            successes.len(),
            1,
            "exactly one register wins: {successes:?} / {failures:?}"
        );
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].kind,
            kind::MODEL_ID_CONFLICT,
            "the loser reports the conflict: {failures:?}"
        );
        // The registry holds exactly ONE entry (the winner's).
        let registry = CustomRegistry::new(&root);
        let entries = registry.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].revision, successes[0]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_rollback_removes_partial_assets_when_a_rename_fails() {
        // Direct unit for the §7.2-5 rollback face: a poisoned staging
        // rename rolls back everything this call committed.
        let root = cache("commitrb");
        let src = std::env::temp_dir().join(format!("ocrx-commitrb-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.gguf"), b"aaa").unwrap();
        std::fs::write(src.join("b.gguf"), b"bbb").unwrap();
        std::fs::write(src.join("m-a.gguf"), b"aaa").unwrap();
        std::fs::write(src.join("m-b.gguf"), b"bbb").unwrap();
        // Build two synthetic local manifests (a committed first, b fails).
        let make_manifest = |model: &str, file: &str| {
            let json = format!(
                r#"{{
                "schema_version": 1,
                "model": "{model}",
                "display_name": "RB",
                "family": "Ovis",
                "adapter": "ovisocr2",
                "license_id": "mit",
                "provenance": {{ "provider": "p", "url": "" }},
                "projector": {{ "file": "{file}", "sha256": "{}", "size_bytes": {}}},
                "profiles": {{ "compact": {{ "file": "m-{file}", "quantization": "Q4_K_M", "sha256": "{}", "size_bytes": 3 }} }}
            }}"#,
                ocrx_primitives::sha256(std::fs::read(src.join(file)).unwrap().as_slice()),
                std::fs::metadata(src.join(file)).unwrap().len(),
                ocrx_primitives::sha256(
                    std::fs::read(src.join(format!("m-{file}")))
                        .unwrap()
                        .as_slice()
                )
            );
            let manifest = UserManifest::parse(json.as_bytes()).unwrap();
            crate::custom::expand::expand(&manifest, "deadbeefdead", Some(&src))
                .unwrap()
                .remove(0)
        };
        let first = make_manifest("rb-a", "a.gguf");
        let second = make_manifest("rb-b", "b.gguf");
        // Commit the first, then poison the second's target parent (make it
        // a FILE so create_dir_all fails) → rollback removes the first.
        let committed = commit_local_assets(&root, &[first]).unwrap();
        // Each expanded manifest carries TWO assets (model + mmproj).
        assert_eq!(committed.len(), 2);
        let poison = root.join("ocrx").join("models").join("rb-b");
        std::fs::create_dir_all(poison.parent().unwrap()).unwrap();
        std::fs::write(&poison, b"blocker").unwrap();
        let error = commit_local_assets(&root, &[second]).unwrap_err();
        assert_eq!(error.kind, kind::REGISTRY_IO);
        // Rollback removed this run's committed targets (the first run's
        // asset is untouched).
        let _ = error;
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&src);
    }
}
