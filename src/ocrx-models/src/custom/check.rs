//! The static pre-check core (requirement §5.4): the authoritative
//! "try-before-register" answer, shared byte-for-byte with `model
//! register` — one validation implementation, no second rule set (V3).
//! ZERO side effects: this module never writes the registry or the cache
//! (V3 discriminator).

use std::path::Path;

use super::manifest::UserManifest;
use super::{RegistrationError, SourceMode, kind};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
/// One judgment row of the §5.4 check table.
pub struct CheckItem {
    /// Stable row key (the JSON face keeps this machine-readable).
    pub name: &'static str,
    /// `ok` | `fail` | `unknown` — `unknown` marks the honest boundary
    /// (runtime loadability) and rows after a failure.
    pub state: CheckState,
    /// Human detail: the ✓/✗ face carries the measured facts; ✗ rows
    /// embed the B.0 rule/cause/fix annotations.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
/// Row state (§5.4 table): `✓` / `✗` / `?`.
pub enum CheckState {
    Ok,
    Fail,
    Unknown,
}

impl CheckState {
    /// The text-face glyph.
    #[must_use]
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Ok => "✓",
            Self::Fail => "✗",
            Self::Unknown => "?",
        }
    }

    /// The JSON-face spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fail => "fail",
            Self::Unknown => "unknown",
        }
    }
}

/// The full static pre-check report (§5.4): per-row judgments + the
/// overall verdict. The LAST row always states the honest boundary:
/// loadability is `unknown` until install / `model smoke`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CheckReport {
    pub schema_version: u32,
    pub action: &'static str,
    pub model: String,
    pub adapter: String,
    pub passed: bool,
    pub items: Vec<CheckItem>,
    /// The derived revision when the static rules pass (a preview of what
    /// register would pin; absent on failure).
    pub revision: Option<String>,
}

impl CheckReport {
    /// The `--report json` face (§7.5 machine-readable hook).
    ///
    /// # Errors
    ///
    /// Serialization failures (plain strings only — never in practice).
    pub fn to_json(&self) -> Result<String, RegistrationError> {
        serde_json::to_string(self).map_err(|error| {
            RegistrationError::new(
                kind::MANIFEST_SCHEMA,
                format!("check report does not serialize: {error}"),
            )
        })
    }

    /// The text face: the §5.4 judgment table, one row per line, ending
    /// with the honest-boundary row.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut lines = Vec::new();
        for item in &self.items {
            let label = format!("{:<18}", format!("{} ...", item.name));
            lines.push(format!("{} {} {}", label, item.state.glyph(), item.detail));
        }
        lines.join("\n")
    }
}

/// Runs the FULL static pre-check (§6.2 + §5.1 static items, plus the
/// local file-presence face when `assets_dir` is set). Zero side effects:
/// no registry read/write, no cache writes, no network.
#[allow(clippy::too_many_lines)] // the judgment table IS the deliverable
#[allow(unused_assignments)] // the push! macro writes `failed` in branches
// rustc cannot statically prove are read
#[allow(clippy::case_sensitive_file_extension_comparisons)] // D-15 pins lowercase .gguf
pub fn check_manifest(manifest_bytes: &[u8], assets_dir: Option<&Path>) -> CheckReport {
    let mut items: Vec<CheckItem> = Vec::new();
    let mut failed = false;
    let mut model = String::new();
    let mut adapter = String::new();
    let mut revision = None;

    macro_rules! push {
        ($name:expr, $state:expr, $detail:expr) => {{
            if failed {
                // Rows after the first failure are unknown (not judged).
                items.push(CheckItem {
                    name: $name,
                    state: CheckState::Unknown,
                    detail: "not judged (previous row failed)".to_owned(),
                });
            } else {
                let state: CheckState = $state;
                failed |= state == CheckState::Fail;
                items.push(CheckItem {
                    name: $name,
                    state,
                    detail: $detail,
                });
            }
        }};
    }

    // Parse face.
    let manifest = match UserManifest::parse(manifest_bytes) {
        Ok(manifest) => Some(manifest),
        Err(error) => {
            push!(
                "schema",
                CheckState::Fail,
                format!(
                    "{} | cause: {} | fix: {}",
                    error.message, error.cause, error.suggestion
                )
            );
            None
        }
    };
    let Some(manifest) = manifest else {
        return finish(items, model, adapter, failed, revision);
    };
    manifest.model.clone_into(&mut model);
    manifest.adapter.clone_into(&mut adapter);

    // Field rules (the shared validator, mode-aware).
    let mode = if assets_dir.is_some() {
        SourceMode::Local
    } else {
        SourceMode::Remote
    };
    match manifest.validate(mode) {
        Ok(()) => {
            push!("schema", CheckState::Ok, "v1".to_owned());
        }
        Err(error) => {
            let target = match error.kind.as_str() {
                k if k == kind::MANIFEST_FIELD || k == kind::MANIFEST_SCHEMA => "schema",
                k if k == kind::MODEL_ID_INVALID || k == kind::MODEL_ID_CONFLICT => "model id",
                k if k == kind::INCOMPATIBLE_BINDING => "adapter",
                k if k == kind::PROFILE_NAME_INVALID => "profiles",
                k if k == kind::ASSET_FORMAT_REJECTED => "file format",
                k if k == kind::HASH_MISSING => "hashes",
                k if k == kind::URL_NOT_HTTPS
                    || k == kind::URL_CREDENTIALS_REJECTED
                    || k == kind::URL_QUERY_REJECTED =>
                {
                    "urls"
                }
                _ => "schema",
            };
            push!(
                target,
                CheckState::Fail,
                format!(
                    "{} | cause: {} | fix: {}",
                    error.message, error.cause, error.suggestion
                )
            );
            // Rows after the failure are not judged (unknown).
            for name in [
                "model id",
                "adapter",
                "asset roles",
                "file format",
                "hashes",
                "urls",
            ] {
                if !items.iter().any(|item| item.name == name) {
                    items.push(CheckItem {
                        name,
                        state: CheckState::Unknown,
                        detail: "not judged (previous row failed)".to_owned(),
                    });
                }
            }
            items.push(CheckItem {
                name: "runtime loadability",
                state: CheckState::Unknown,
                detail: "unknown until install / model smoke".to_owned(),
            });
            return finish(items, model, adapter, true, None);
        }
    }
    push!("model id", CheckState::Ok, format!("{}", manifest.model));
    push!(
        "adapter",
        CheckState::Ok,
        format!("{} (registered)", manifest.adapter)
    );
    push!("asset roles", CheckState::Ok, "model + mmproj".to_owned());

    // File-format face (D-15): suffix rule on both roles.
    let all_files = std::iter::once(&manifest.projector)
        .chain(manifest.profiles.values())
        .collect::<Vec<_>>();
    let gguf_ok = all_files.iter().all(|asset| asset.file.ends_with(".gguf"));
    push!(
        "file format",
        if gguf_ok {
            CheckState::Ok
        } else {
            CheckState::Fail
        },
        format!(
            "{}/{} .gguf (suffix only — not a format proof, D-15)",
            all_files
                .iter()
                .filter(|a| a.file.ends_with(".gguf"))
                .count(),
            all_files.len()
        )
    );
    if failed {
        return finish(items, model, adapter, failed, revision);
    }

    // Hash/url completeness face.
    let with_hash = all_files.iter().filter(|a| a.sha256.is_some()).count();
    push!(
        "hashes",
        if mode == SourceMode::Local {
            // Local mode: pins may be omitted (TOFU fills them).
            CheckState::Ok
        } else if with_hash == all_files.len() {
            CheckState::Ok
        } else {
            CheckState::Fail
        },
        format!("{with_hash}/{} declared", all_files.len())
    );
    let with_clean_url = all_files
        .iter()
        .filter(|asset| {
            asset
                .source_url
                .as_deref()
                .is_none_or(|url| url.starts_with("https://"))
        })
        .count();
    push!(
        "urls",
        if with_clean_url == all_files.len() {
            CheckState::Ok
        } else {
            CheckState::Fail
        },
        format!("{with_clean_url}/{} https, no credentials", all_files.len())
    );
    if failed {
        return finish(items, model, adapter, failed, revision);
    }

    // Local file presence (only with --assets).
    match assets_dir {
        Some(dir) => {
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for asset in &all_files {
                if dir.join(&asset.file).is_file() {
                    found.push(asset.file.clone());
                } else {
                    missing.push(asset.file.clone());
                }
            }
            push!(
                "local files",
                if missing.is_empty() {
                    CheckState::Ok
                } else {
                    CheckState::Fail
                },
                format!(
                    "{}/{} found (with --assets {})",
                    found.len(),
                    all_files.len(),
                    dir.display()
                )
            );
            if !missing.is_empty() {
                return finish(items, model, adapter, true, None);
            }
        }
        None => {
            push!(
                "local files",
                CheckState::Unknown,
                "not checked (no --assets)".to_owned()
            );
        }
    }

    // The honest boundary (§5.4): loadability converges at runtime.
    items.push(CheckItem {
        name: "runtime loadability",
        state: CheckState::Unknown,
        detail: "unknown until install / model smoke".to_owned(),
    });
    if let Ok((derived, _full)) = super::registry::derive_revision(&manifest) {
        revision = Some(derived);
    }
    finish(items, model, adapter, failed, revision)
}

fn finish(
    items: Vec<CheckItem>,
    model: String,
    adapter: String,
    failed: bool,
    revision: Option<String>,
) -> CheckReport {
    CheckReport {
        schema_version: 1,
        action: "check",
        model,
        adapter,
        passed: !failed,
        items,
        revision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_REMOTE: &str = r#"{
        "schema_version": 1,
        "model": "check-ft",
        "display_name": "Check Fixture",
        "family": "Ovis",
        "adapter": "ovisocr2",
        "license_id": "apache-2.0",
        "provenance": { "provider": "p", "url": "" },
        "projector": { "file": "mmproj-F16.gguf", "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "size_bytes": 12, "source_url": "https://e.invalid/mmproj.gguf" },
        "profiles": {
            "balanced": { "file": "ft-Q5.gguf", "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "size_bytes": 11, "quantization": "Q5_K_M", "source_url": "https://e.invalid/ft-Q5.gguf" }
        }
    }"#;

    #[test]
    fn a_clean_remote_manifest_passes_with_the_honest_boundary_row() {
        let report = check_manifest(GOOD_REMOTE.as_bytes(), None);
        assert!(report.passed);
        assert_eq!(report.model, "check-ft");
        assert_eq!(report.adapter, "ovisocr2");
        let names: Vec<_> = report.items.iter().map(|item| item.name).collect();
        assert_eq!(
            names,
            [
                "schema",
                "model id",
                "adapter",
                "asset roles",
                "file format",
                "hashes",
                "urls",
                "local files",
                "runtime loadability"
            ]
        );
        let last = report.items.last().unwrap();
        assert_eq!(last.state, CheckState::Unknown);
        assert!(last.detail.contains("unknown until install"));
        assert!(
            report.revision.is_some(),
            "pass reports the derived revision"
        );
        assert!(report.to_text().contains("✓"));
        assert!(report.to_text().contains('?'));
        // The JSON face round-trips the verdict.
        let json = report.to_json().unwrap();
        assert!(json.contains("\"passed\":true"));
        assert!(json.contains("\"state\":\"unknown\""));
    }

    #[test]
    fn violations_fail_their_row_with_rule_cause_fix_annotations() {
        // B-01: adapter outside the whitelist.
        let bad = GOOD_REMOTE.replace("\"adapter\": \"ovisocr2\"", "\"adapter\": \"qwen3-vl\"");
        let report = check_manifest(bad.as_bytes(), None);
        assert!(!report.passed);
        let adapter_row = report
            .items
            .iter()
            .find(|item| item.name == "adapter")
            .unwrap();
        assert_eq!(adapter_row.state, CheckState::Fail);
        assert!(adapter_row.detail.contains("qwen3-vl"));
        assert!(adapter_row.detail.contains("fix:"), "three-part face");
        // Rows after the failure are unknown (not judged).
        assert!(
            report
                .items
                .iter()
                .filter(|item| item.state == CheckState::Unknown)
                .count()
                >= 1
        );
        assert!(report.revision.is_none());
    }

    #[test]
    fn asset_format_rows_carry_the_d15_note() {
        let bad = GOOD_REMOTE.replace("ft-Q5.gguf", "weights.safetensors");
        let report = check_manifest(bad.as_bytes(), None);
        let row = report
            .items
            .iter()
            .find(|item| item.name == "file format")
            .unwrap();
        assert_eq!(row.state, CheckState::Fail);
        assert!(row.detail.contains("not a format proof"));
    }

    #[test]
    fn local_presence_faces_run_only_with_assets_dir() {
        let dir = std::env::temp_dir().join(format!("ocrx-check-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mmproj-F16.gguf"), b"x").unwrap();
        // One file present, one missing → fail with the found count.
        let report = check_manifest(GOOD_REMOTE.as_bytes(), Some(&dir));
        let row = report
            .items
            .iter()
            .find(|item| item.name == "local files")
            .unwrap();
        assert_eq!(row.state, CheckState::Fail);
        assert!(row.detail.contains("1/2 found"));
        // With both files present the row passes.
        std::fs::write(dir.join("ft-Q5.gguf"), b"y").unwrap();
        let report = check_manifest(GOOD_REMOTE.as_bytes(), Some(&dir));
        let row = report
            .items
            .iter()
            .find(|item| item.name == "local files")
            .unwrap();
        assert_eq!(row.state, CheckState::Ok);
        assert!(row.detail.contains("2/2 found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_manifest_json_is_a_failed_schema_row() {
        let report = check_manifest(b"{ not json", None);
        assert!(!report.passed);
        let row = report.items.first().unwrap();
        assert_eq!(row.name, "schema");
        assert_eq!(row.state, CheckState::Fail);
    }
}
