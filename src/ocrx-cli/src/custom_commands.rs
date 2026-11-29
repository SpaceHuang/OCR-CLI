//! Custom-model command faces (requirement §5.4/§7.2/§7.3): `model check`
//! (zero-side-effect static pre-check), `model register` (single
//! transaction), `model unregister` (entry + revision cleanup). All faces
//! resolve the cache root through the single entry (D-14).

use std::path::PathBuf;

/// Dispatches one parsed custom-model command. Every failure takes the
/// B.0 face (human stderr with cause/fix, or the schema-v1 failure object
/// for `--report json`) and the frozen exit-code families (§10.4).
pub fn run(
    action: &str,
    manifest: Option<String>,
    assets: Option<String>,
    force: bool,
    report_json: bool,
) {
    let cache_root = ocrx_models::default_cache_root();
    match action {
        "check" => {
            let path = manifest
                .map(PathBuf::from)
                .expect("parser guarantees the path");
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!(
                        "error code=4 kind=manifest_schema cannot read manifest {}: {error}",
                        path.display()
                    );
                    std::process::exit(4);
                }
            };
            let assets_dir = assets
                .as_deref()
                .map(PathBuf::from)
                .map(|dir| dir.canonicalize().unwrap_or(dir));
            // ZERO side effects: parse + static judgments only (V3).
            let report = ocrx_models::custom::check::check_manifest(&bytes, assets_dir.as_deref());
            if report_json {
                match report.to_json() {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("{error}");
                        std::process::exit(5);
                    }
                }
            } else {
                println!("{}", report.to_text());
            }
            if !report.passed {
                std::process::exit(4);
            }
        }
        "register" => {
            let path = manifest
                .map(PathBuf::from)
                .expect("parser guarantees the path");
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!(
                        "error code=4 kind=manifest_schema cannot read manifest {}: {error}",
                        path.display()
                    );
                    std::process::exit(4);
                }
            };
            let assets_dir = assets
                .as_deref()
                .map(PathBuf::from)
                .map(|dir| dir.canonicalize().unwrap_or(dir));
            let outcome = ocrx_models::custom::transaction::register(
                ocrx_models::custom::transaction::RegisterRequest {
                    cache_root: &cache_root,
                    manifest_bytes: &bytes,
                    manifest_path: &path.to_string_lossy(),
                    assets_dir: assets_dir.as_deref(),
                    force,
                },
            );
            match outcome {
                Ok(outcome) => print_register_summary(&outcome, report_json),
                Err(error) => exit_registration_error(&error, report_json),
            }
        }
        "unregister" => {
            let id = manifest.expect("parser guarantees the id");
            match ocrx_models::custom::transaction::unregister(&cache_root, &id, force) {
                Ok(revisions) => {
                    println!(
                        "unregistered: id={id} (removed {} revision directories)",
                        revisions.len()
                    );
                }
                Err(error) => exit_registration_error(&error, report_json),
            }
        }
        _ => unreachable!("custom model action parsed by the CLI"),
    }
}

/// The register success faces (B-14 shape): per-file pin lines, the hash
/// note, the registration summary (id/adapter/profiles/revision/source,
/// §7.2), and the honest loadability note. `--report json` emits the
/// machine-readable summary (§7.5).
fn print_register_summary(
    outcome: &ocrx_models::custom::transaction::RegisterOutcome,
    report_json: bool,
) {
    let entry = outcome.entry();
    let profiles: Vec<String> = entry
        .effective_manifest
        .ordered_profiles()
        .into_iter()
        .map(str::to_owned)
        .collect();
    if report_json {
        let installed_files = usize::from(entry.source_mode == "local") * 2;
        println!(
            "{}",
            serde_json::json!({
                "schema_version": 1,
                "action": "register",
                "model": entry.model,
                "adapter": entry.effective_manifest.adapter,
                "revision": entry.revision,
                "profiles": profiles,
                "source_mode": entry.source_mode,
                "already_registered": outcome.already_registered(),
                "installed_files": installed_files,
            })
        );
        return;
    }
    let local = entry.source_mode == "local";
    let hash_note = if local {
        "hashes are now pinned to these exact files; any later modification will be rejected"
    } else {
        "hashes are declared pins; they are verified at install"
    };
    println!(
        "registering {} (adapter={})",
        entry.model, entry.effective_manifest.adapter
    );
    for file in std::iter::once(&entry.effective_manifest.projector)
        .chain(entry.effective_manifest.profiles.values())
    {
        let pin = file
            .sha256
            .as_deref()
            .map(|hash| format!("{}\u{2026}", &hash[..8]))
            .unwrap_or_else(|| "(none)".to_owned());
        let origin = if local { "from file" } else { "declared" };
        println!("  {} ........ pinned sha256 {pin} ({origin})", file.file);
    }
    println!("{hash_note}");
    let mark = if outcome.already_registered() {
        " (already registered; no change)"
    } else {
        ""
    };
    println!(
        "registered: id={} revision={} profiles={} source={}{}",
        entry.model,
        entry.revision,
        profiles.join(","),
        entry.source_mode,
        mark
    );
    println!("note: loadability is NOT checked at registration - run a scan after install");
}

/// B.0 failure face for the custom-model commands. Exit codes:
/// manifest/binding/conflict = 4, registry IO = 5 (§10.4).
pub(crate) fn exit_registration_error(
    error: &ocrx_models::custom::RegistrationError,
    report_json: bool,
) -> ! {
    let code = error.exit_code();
    if report_json {
        println!(
            "{}",
            ocrx_output::ErrorReport {
                code,
                kind: error.kind.clone(),
                message: error.message.clone(),
                cause: (!error.cause.is_empty()).then(|| error.cause.clone()),
                suggestion: (!error.suggestion.is_empty()).then(|| error.suggestion.clone()),
            }
            .to_json()
        );
    } else {
        eprintln!("error code={code} kind={} {}", error.kind, error.message);
        if !error.cause.is_empty() {
            eprintln!("  cause: {}", error.cause);
        }
        if !error.suggestion.is_empty() {
            eprintln!("  fix  : {}", error.suggestion);
        }
    }
    std::process::exit(i32::from(code));
}
