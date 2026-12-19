//! User manifest schema v1 (requirement §6.1) and the shared static
//! validation core (§6.2/§5.1) behind `model check` AND `model register`
//! — one authority, no second rule set (§12/V3).
//!
//! The schema is pure data (§5.3): no script, hook, prompt, or generation
//! field can be expressed — unknown fields are rejected outright (B-08).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{REGISTERED_ADAPTERS, RegistrationError, SourceMode, kind};

/// One user-declared asset (the `projector` and every `profiles` value).
/// Remote manifests must pin all three faces (sha256/size_bytes/source_url);
/// local imports may omit them (TOFU re-hash, D-10). A declared-but-wrong
/// pin is rejected BEFORE any copy (`asset_pin_mismatch`, register time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAsset {
    /// Single safe path segment ending in `.gguf` (D-15).
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Required on `profiles` entries; display-only (never matching).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
}

/// `provenance` (§6.2): required self-description; the URL faces the SAME
/// credential/query rejection as asset URLs (D-23①).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserProvenance {
    pub provider: String,
    /// HTTPS or the empty string (local self-description may be empty).
    pub url: String,
}

/// User manifest schema v1 (§6.1): one model, one JSON file. Profiles are a
/// map so JSON key order never carries meaning (D-20/RBLK-2: `auto`
/// resolves via the fixed vocabulary, and equivalent reorderings do not
/// change the effective manifest).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserManifest {
    pub schema_version: u32,
    pub model: String,
    pub display_name: String,
    pub family: String,
    pub adapter: String,
    pub license_id: String,
    pub provenance: UserProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// The shared projector (`mmproj` role, revision scope).
    pub projector: UserAsset,
    /// 1–4 profile rungs keyed by the frozen vocabulary (D-4).
    pub profiles: BTreeMap<String, UserAsset>,
}

impl UserManifest {
    /// Current user-manifest schema version.
    pub const SCHEMA_VERSION: u32 = 1;

    /// Parses one manifest file's bytes. Unknown fields and shape violations
    /// surface as `manifest_schema` / `asset_role_missing` (B-02: a missing
    /// `projector` IS an incomplete role set).
    ///
    /// # Errors
    ///
    /// [`RegistrationError`] with the §11.2 kind vocabulary.
    pub fn parse(bytes: &[u8]) -> Result<Self, RegistrationError> {
        parse_manifest(bytes)
    }

    /// Shared static validation (§6.2). `model check` and `model register`
    /// both call THIS function (V3: no second判定逻辑).
    ///
    /// # Errors
    ///
    /// The FIRST violation (B.0: the message names the offending field,
    /// the rule, and at least one executable fix).
    pub fn validate(&self, mode: SourceMode) -> Result<(), RegistrationError> {
        validate_manifest(self, mode)
    }

    /// The declared profile names in the fixed vocabulary resolution order
    /// (D-20) — never the JSON key order.
    #[must_use]
    pub fn ordered_profiles(&self) -> Vec<&str> {
        super::PROFILE_VOCABULARY
            .iter()
            .filter(|name| self.profiles.contains_key(**name))
            .copied()
            .collect()
    }
}

/// Strips userinfo/query/fragment from a URL for error echoes and receipts
/// (B.0 credential exception + D-23③: `scheme://host/path` only — the
/// secret value is never printed).
#[must_use]
pub fn redact_url(raw: &str) -> String {
    let (scheme, rest) = raw.split_once("://").map_or(("", raw), |(s, r)| (s, r));
    let authority_path = rest.split(['?', '#']).next().unwrap_or(rest);
    let authority_path = match authority_path.split_once('@') {
        Some((_credentials, without)) => without,
        None => authority_path,
    };
    if scheme.is_empty() {
        authority_path.to_owned()
    } else {
        format!("{scheme}://{authority_path}")
    }
}

/// The D-15 suffix rule: every declared asset file must end in `.gguf`.
const GGUF_SUFFIX: &str = ".gguf";

fn parse_manifest(bytes: &[u8]) -> Result<UserManifest, RegistrationError> {
    serde_json::from_slice::<UserManifest>(bytes).map_err(|error| {
        let text = error.to_string();
        // B-08: an unknown field is the "manifest carries executable
        // semantics" attempt — name the field explicitly.
        if let Some(field) = text
            .split("unknown field `")
            .nth(1)
            .and_then(|rest| rest.split('`').next())
        {
            return RegistrationError::new(
                kind::MANIFEST_SCHEMA,
                format!("unknown field \"{field}\" in manifest"),
            )
            .with_rule(
                "user manifests are pure data (requirement §5.3/§6.2): generation \
                 parameters, prompts, and hooks are frozen per adapter and cannot \
                 be declared",
                "remove the field — the accepted schema is the template shipped \
                 with this release (requirement §6.1)",
            );
        }
        // B-02: a missing `projector` IS an incomplete role set.
        if text.contains("missing field `projector`") {
            return RegistrationError::new(
                kind::ASSET_ROLE_MISSING,
                "manifest declares role set {model}; required {model, mmproj}",
            )
            .with_rule(
                "exactly two required asset roles are supported: model + mmproj \
                 (requirement §5.1-3)",
                "obtain the matching mmproj (usually mmproj-*.gguf from the same \
                 repo/revision) and declare it under \"projector\"",
            );
        }
        RegistrationError::new(
            kind::MANIFEST_SCHEMA,
            format!("manifest is not a valid schema-v1 user manifest: {text}"),
        )
        .with_rule(
            "schema_version must be 1 and the field set is closed (requirement §6.1/§6.2)",
            "compare against the shipped template and fix the first offending field",
        )
    })
}

fn validate_manifest(manifest: &UserManifest, mode: SourceMode) -> Result<(), RegistrationError> {
    if manifest.schema_version != UserManifest::SCHEMA_VERSION {
        return Err(RegistrationError::new(
            kind::MANIFEST_SCHEMA,
            format!(
                "schema_version {} is not supported (only 1)",
                manifest.schema_version
            ),
        )
        .with_rule(
            "the user manifest schema version is 1 (requirement §6.1)",
            "set \"schema_version\": 1",
        ));
    }
    validate_model_id(&manifest.model)?;
    if manifest.display_name.trim().is_empty() || manifest.family.trim().is_empty() {
        return Err(RegistrationError::new(
            kind::MANIFEST_FIELD,
            "display_name and family must be non-empty",
        )
        .with_rule(
            "display fields are required (requirement §6.2); they never affect \
             execution identity or checkpoint comparison",
            "set a human-readable \"display_name\" and \"family\"",
        ));
    }
    if manifest.license_id.trim().is_empty() {
        return Err(
            RegistrationError::new(kind::MANIFEST_FIELD, "license_id must be non-empty").with_rule(
                "custom models carry an unknown license — the declared id is shown \
             at the consent gate and recorded in receipts (requirement §6.2/D-8)",
                "set the SPDX id of the weights' license (e.g. \"apache-2.0\")",
            ),
        );
    }
    if !REGISTERED_ADAPTERS.contains(&manifest.adapter.as_str()) {
        return Err(RegistrationError::new(
            kind::INCOMPATIBLE_BINDING,
            format!(
                "adapter '{}' is not a registered protocol adapter (registered: {})",
                manifest.adapter,
                REGISTERED_ADAPTERS.join(", ")
            ),
        )
        .with_rule(
            "manifest field \"adapter\" must be one of: ovisocr2, ovisocr3, paddleocr-vl \
             (requirement §5.1-1)",
            "if the weights are Ovis-family (OvisOCR2/3 or a same-base \
             finetune), set \"adapter\" accordingly and re-run check; \
             otherwise this model cannot be registered by manifest — \
             new-architecture support is a product integration",
        ));
    }
    if manifest.provenance.provider.trim().is_empty() {
        return Err(RegistrationError::new(
            kind::MANIFEST_FIELD,
            "provenance.provider must be non-empty",
        )
        .with_rule(
            "provenance is a required self-description (requirement §6.2); it is \
             shown as declared-but-NOT-verified at the consent gate",
            "set \"provider\" (e.g. \"self-converted\", \"huggingface\")",
        ));
    }
    validate_declared_url(&manifest.provenance.url, "provenance.url", true)?;
    if let Some(revision) = &manifest.source_revision {
        if revision.chars().count() > 128 {
            return Err(RegistrationError::new(
                kind::MANIFEST_FIELD,
                "source_revision exceeds 128 characters (audit display field)",
            )
            .with_rule(
                "source_revision is an optional free-text audit field capped at \
                 128 characters (requirement §6.2)",
                "shorten the value; the EFFECTIVE revision is derived from the \
                 manifest content, not from this field",
            ));
        }
    }
    validate_asset(&manifest.projector, "projector", mode)?;
    if manifest.profiles.is_empty() || manifest.profiles.len() > super::PROFILE_VOCABULARY.len() {
        return Err(RegistrationError::new(
            kind::MANIFEST_FIELD,
            format!(
                "profiles must declare 1-4 entries from the vocabulary: {}",
                super::PROFILE_VOCABULARY.join(", ")
            ),
        )
        .with_rule(
            "profile names must be from the frozen four-word vocabulary \
             (requirement §6.2/D-4)",
            "rename the entries, e.g. \"balanced\": {{…}}",
        ));
    }
    for (name, asset) in &manifest.profiles {
        if !super::PROFILE_VOCABULARY.contains(&name.as_str()) {
            return Err(RegistrationError::new(
                kind::PROFILE_NAME_INVALID,
                format!(
                    "profile '{name}' is outside the allowed vocabulary ({})",
                    super::PROFILE_VOCABULARY.join(", ")
                ),
            )
            .with_rule(
                "profile names must be from {compact, balanced, quality, \
                 reference} (requirement §6.2/D-4)",
                format!(
                    "rename the entry, e.g. \"{}\": {{…}}",
                    super::PROFILE_VOCABULARY[0]
                ),
            ));
        }
        if asset.quantization.as_deref().is_none_or(str::is_empty) {
            return Err(RegistrationError::new(
                kind::MANIFEST_FIELD,
                format!("profile '{name}' must declare a non-empty \"quantization\""),
            )
            .with_rule(
                "quantization is required per profile and display-only \
                 (requirement §6.2)",
                "set e.g. \"quantization\": \"Q5_K_M\"",
            ));
        }
        validate_asset(asset, &format!("profiles.{name}"), mode)?;
    }
    Ok(())
}

/// Model id rules (§6.2): `[a-z0-9-]`, 1–32; `auto` is a reserved selector
/// keyword (`model_id_invalid`); builtin ids collide with the catalog
/// (`model_id_conflict`, B-07).
fn validate_model_id(id: &str) -> Result<(), RegistrationError> {
    let charset_ok = !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if id == "auto" {
        return Err(RegistrationError::new(
            kind::MODEL_ID_INVALID,
            "model id 'auto' is a reserved selector keyword",
        )
        .with_rule(
            "ids must match [a-z0-9-], length 1-32, and may not be the \
             reserved word auto (requirement §6.2)",
            "choose a custom id, e.g. 'my-ovis2-finetune'",
        ));
    }
    if !charset_ok {
        return Err(RegistrationError::new(
            kind::MODEL_ID_INVALID,
            format!("model id '{id}' violates the id rules ([a-z0-9-], length 1-32)"),
        )
        .with_rule(
            "ids must match [a-z0-9-], length 1-32 (requirement §6.2)",
            "lowercase letters, digits, and hyphens only",
        ));
    }
    if matches!(id, "ovisocr2" | "ovisocr3" | "paddleocr-vl") {
        return Err(RegistrationError::new(
            kind::MODEL_ID_CONFLICT,
            format!("model id '{id}' collides with a builtin model"),
        )
        .with_rule(
            "user model ids must not equal builtin catalog ids (requirement §6.2)",
            "choose a custom id, e.g. 'ovisocr2-community-q6'",
        ));
    }
    Ok(())
}

/// URL rules (§6.2/D-23①): HTTPS, no userinfo, no query, no fragment. The
/// echoed URL is always the redacted `scheme://host/path` form (B.0
/// credential exception — the secret value is never printed).
fn validate_declared_url(
    raw: &str,
    label: &str,
    allow_empty: bool,
) -> Result<(), RegistrationError> {
    if raw.is_empty() {
        if allow_empty {
            return Ok(());
        }
        return Err(RegistrationError::new(
            kind::URL_NOT_HTTPS,
            format!("{label} is empty; remote assets must pin an https URL"),
        )
        .with_rule(
            "all remote asset URLs must be https (requirement §6.2)",
            "remove \"source_url\" (local import) or pin the direct https URL",
        ));
    }
    if !raw.starts_with("https://") {
        return Err(RegistrationError::new(
            kind::URL_NOT_HTTPS,
            format!("{label} uses plain http: {}", redact_url(raw)),
        )
        .with_rule(
            "all remote asset URLs must be https (requirement §6.2)",
            "use the https URL of the file",
        ));
    }
    let authority = raw["https://".len()..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(RegistrationError::new(
            kind::URL_CREDENTIALS_REJECTED,
            format!(
                "{label} carries userinfo credentials (redacted URL: {})",
                redact_url(raw)
            ),
        )
        .with_rule(
            "custom URLs must not carry userinfo (user:pass@) — consent text \
             and receipts must never hold credentials (requirement D-23①)",
            "use the credential-free URL; the violating URL is echoed in \
             redacted form only",
        ));
    }
    if raw.contains('?') || raw.contains('#') {
        return Err(RegistrationError::new(
            kind::URL_QUERY_REJECTED,
            format!(
                "{label} carries a query string or fragment (redacted URL: {})",
                redact_url(raw)
            ),
        )
        .with_rule(
            "custom asset URLs must not carry query parameters or fragments — \
             signed URLs (e.g. ?token=…) would leak secrets into the consent \
             screen and receipt (requirement D-23①)",
            "use the plain direct https URL of the file; signed-URL support is \
             tracked as a future item (P2)",
        ));
    }
    Ok(())
}

/// Per-asset rules (§6.2): safe single-segment file name ending in `.gguf`
/// (D-15), well-formed declared pins, and mode-aware completeness
/// (remote = full pin triple required, B-05).
fn validate_asset(
    asset: &UserAsset,
    label: &str,
    mode: SourceMode,
) -> Result<(), RegistrationError> {
    if !is_safe_file_name(&asset.file) {
        return Err(RegistrationError::new(
            kind::MANIFEST_FIELD,
            format!(
                "{label}.file '{}' is not a safe single path segment",
                asset.file
            ),
        )
        .with_rule(
            "asset file names are single safe segments: no separators, drive \
             letters, dot segments, or whitespace (requirement §6.2)",
            "declare the plain file name, e.g. \"model.gguf\"",
        ));
    }
    if !asset.file.ends_with(GGUF_SUFFIX) {
        return Err(RegistrationError::new(
            kind::ASSET_FORMAT_REJECTED,
            format!("asset file '{}' does not end with .gguf", asset.file),
        )
        .with_rule(
            "model and mmproj files must end with .gguf (requirement D-15); \
             the suffix check is not a format proof — a fake .gguf or an \
             unsupported quantization still fails at load time",
            "convert the weights to GGUF (+mmproj) with a llama.cpp-compatible \
             tool, then re-register",
        ));
    }
    if let Some(hash) = &asset.sha256 {
        if !is_sha256_hex(hash) {
            return Err(RegistrationError::new(
                kind::MANIFEST_FIELD,
                format!("{label}.sha256 is not a 64-hex sha256 digest"),
            )
            .with_rule(
                "declared pins must be lowercase-able 64-character hex sha256 \
                 values (requirement §6.2)",
                "copy the hash from the source (HF shows it per file) or drop \
                 the field and register from local files",
            ));
        }
    }
    if asset.size_bytes == Some(0) {
        return Err(RegistrationError::new(
            kind::MANIFEST_FIELD,
            format!("{label}.size_bytes declares zero bytes"),
        )
        .with_rule(
            "assets are non-empty files (requirement §6.2)",
            "pin the real byte count of the file",
        ));
    }
    if mode == SourceMode::Remote
        && (asset.sha256.is_none() || asset.size_bytes.is_none() || asset.source_url.is_none())
    {
        return Err(RegistrationError::new(
            kind::HASH_MISSING,
            format!(
                "remote asset '{}' has no {} (remote manifests must pin \
                 sha256 + size_bytes + source_url)",
                asset.file,
                if asset.sha256.is_none() {
                    "sha256/size_bytes"
                } else if asset.size_bytes.is_none() {
                    "size_bytes"
                } else {
                    "source_url"
                }
            ),
        )
        .with_rule(
            "remote (source_url) assets must pin sha256 + size_bytes \
             (requirement §6.2/D-10)",
            "copy the hash from the source (HF shows it per file) and add it, \
             or register from local files: ocrx model register <manifest> \
             --assets <dir>",
        ));
    }
    if let Some(url) = &asset.source_url {
        validate_declared_url(url, &format!("{label}.source_url"), false)?;
    }
    Ok(())
}

fn is_safe_file_name(path: &str) -> bool {
    !path.is_empty()
        && path != "."
        && path != ".."
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.contains('/')
        && !path.contains('\\')
        && !path.contains(':')
        && !path.chars().any(char::is_whitespace)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOTE_JSON: &str = r#"{
        "schema_version": 1,
        "model": "my-ovis2-finetune",
        "display_name": "My OvisOCR2 Finetune (v2 corpus)",
        "family": "Ovis",
        "adapter": "ovisocr2",
        "license_id": "apache-2.0",
        "provenance": {
            "provider": "self-converted",
            "url": "https://git.example.com/ml/finetune-2"
        },
        "source_revision": "8a22290a0c42dbcf84739d6d4c2763f877494ae0",
        "projector": {
            "file": "mmproj-F16.gguf",
            "sha256": "7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f",
            "size_bytes": 204987079,
            "source_url": "https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf"
        },
        "profiles": {
            "balanced": {
                "file": "finetune-Q5_K_M.gguf",
                "sha256": "4ae54c66bfe10000000000000000000000000000000000000000000000000000",
                "size_bytes": 577998720,
                "quantization": "Q5_K_M",
                "source_url": "https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf"
            }
        }
    }"#;

    fn local_json() -> String {
        // Local import: pins omitted (TOFU), provenance url may be empty.
        r#"{
        "schema_version": 1,
        "model": "my-local-ft",
        "display_name": "My Local Finetune",
        "family": "Ovis",
        "adapter": "ovisocr3",
        "license_id": "apache-2.0",
        "provenance": { "provider": "self-converted", "url": "" },
        "projector": { "file": "mmproj-F16.gguf" },
        "profiles": {
            "quality": { "file": "ft-Q8_0.gguf", "quantization": "Q8_0" }
        }
    }"#
        .to_owned()
    }

    fn parse_ok(json: &str) -> UserManifest {
        UserManifest::parse(json.as_bytes()).expect("fixture parses")
    }

    #[test]
    fn valid_remote_manifest_parses_and_validates() {
        let manifest = parse_ok(REMOTE_JSON);
        assert_eq!(manifest.model, "my-ovis2-finetune");
        assert_eq!(manifest.adapter, "ovisocr2");
        assert_eq!(manifest.validate(SourceMode::Remote), Ok(()));
        // Remote completeness is a remote-mode rule only.
        assert_eq!(manifest.validate(SourceMode::Local), Ok(()));
    }

    #[test]
    fn valid_local_manifest_validates_only_in_local_mode() {
        let manifest = UserManifest::parse(local_json().as_bytes()).unwrap();
        assert_eq!(manifest.validate(SourceMode::Local), Ok(()));
        // The same JSON as a REMOTE manifest lacks its pins: hash_missing.
        let error = manifest.validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::HASH_MISSING);
        assert!(
            error.message.contains("mmproj-F16.gguf"),
            "message names the asset: {}",
            error.message
        );
    }

    #[test]
    fn ordered_profiles_follows_the_fixed_vocabulary_not_json_order() {
        // D-20: JSON declares quality before compact; resolution order is
        // the fixed vocabulary — compact first.
        let json = r#"{
            "schema_version": 1, "model": "order-check", "display_name": "O",
            "family": "Ovis", "adapter": "ovisocr2", "license_id": "mit",
            "provenance": { "provider": "p", "url": "" },
            "projector": { "file": "m.gguf", "sha256": "7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f", "size_bytes": 1, "source_url": "https://e.invalid/m.gguf" },
            "profiles": {
                "quality": { "file": "q.gguf", "quantization": "Q8_0", "sha256": "7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f", "size_bytes": 1, "source_url": "https://e.invalid/q.gguf" },
                "compact": { "file": "c.gguf", "quantization": "Q4_K_M", "sha256": "7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f", "size_bytes": 1, "source_url": "https://e.invalid/c.gguf" }
            }
        }"#;
        let manifest = parse_ok(json);
        assert_eq!(manifest.ordered_profiles(), vec!["compact", "quality"]);
    }

    #[test]
    fn schema_version_must_be_one() {
        let json = REMOTE_JSON.replace("\"schema_version\": 1", "\"schema_version\": 2");
        let manifest = parse_ok(&json);
        let error = manifest.validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::MANIFEST_SCHEMA);
        assert!(!error.suggestion.is_empty(), "three-part message");
    }

    #[test]
    fn model_id_charset_and_length_rules() {
        for bad in [
            "My-Model",      // uppercase
            "my_model",      // underscore
            "my model",      // space
            "mødel",         // non-ascii
            "",              // empty
            &"a".repeat(33), // 33 > 32
        ] {
            let json = REMOTE_JSON.replace("my-ovis2-finetune", bad);
            let manifest = parse_ok(&json);
            let error = manifest.validate(SourceMode::Remote).unwrap_err();
            assert_eq!(error.kind, kind::MODEL_ID_INVALID, "id {bad:?}");
        }
        // Length 32 is legal.
        let ok = "a".repeat(32);
        let json = REMOTE_JSON.replace("my-ovis2-finetune", &ok);
        parse_ok(&json).validate(SourceMode::Remote).unwrap();
    }

    #[test]
    fn reserved_ids_are_rejected_with_their_own_kinds() {
        // `auto` (selector keyword) → model_id_invalid.
        let json = REMOTE_JSON.replace("my-ovis2-finetune", "auto");
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::MODEL_ID_INVALID);
        // Builtin ids collide → model_id_conflict (B-07).
        for builtin in ["ovisocr2", "ovisocr3", "paddleocr-vl"] {
            let json = REMOTE_JSON.replace("my-ovis2-finetune", builtin);
            let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
            assert_eq!(error.kind, kind::MODEL_ID_CONFLICT, "builtin {builtin}");
            assert!(error.message.contains(builtin));
        }
    }

    #[test]
    fn empty_display_fields_and_license_are_field_errors() {
        for (field, replacement) in [
            (
                "\"display_name\": \"My OvisOCR2 Finetune (v2 corpus)\"",
                "\"display_name\": \"  \"",
            ),
            ("\"family\": \"Ovis\"", "\"family\": \"\""),
            ("\"license_id\": \"apache-2.0\"", "\"license_id\": \"\""),
        ] {
            let json = REMOTE_JSON.replace(field, replacement);
            let manifest = parse_ok(&json);
            let error = manifest.validate(SourceMode::Remote).unwrap_err();
            assert_eq!(error.kind, kind::MANIFEST_FIELD, "field {field}");
        }
    }

    #[test]
    fn adapter_outside_the_whitelist_is_incompatible_binding() {
        // B-01: the message lists the legal adapters and the fix.
        let json = REMOTE_JSON.replace("\"adapter\": \"ovisocr2\"", "\"adapter\": \"qwen3-vl\"");
        let manifest = parse_ok(&json);
        let error = manifest.validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::INCOMPATIBLE_BINDING);
        assert!(error.message.contains("qwen3-vl"), "echoes the value");
        assert!(
            error.message.contains("ovisocr2") && error.message.contains("ovisocr3"),
            "lists the legal set: {}",
            error.message
        );
        assert!(
            error.suggestion.to_lowercase().contains("register") || !error.suggestion.is_empty()
        );
    }

    #[test]
    fn provenance_rules_match_asset_url_rules() {
        // http provenance → url_not_https.
        let json = REMOTE_JSON.replace(
            "https://git.example.com/ml/finetune-2\"",
            "http://git.example.com/ml/finetune-2\"",
        );
        // (provenance url is the FIRST git.example.com hit in the file; the
        // profile source_url stays https so this is provenance-only)
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_NOT_HTTPS);
        // Empty provenance url is legal (local self-description).
        let json = REMOTE_JSON.replace(
            "\"url\": \"https://git.example.com/ml/finetune-2\"",
            "\"url\": \"\"",
        );
        parse_ok(&json).validate(SourceMode::Remote).unwrap();
        // Userinfo → url_credentials_rejected (D-23①).
        let json = REMOTE_JSON.replace(
            "\"url\": \"https://git.example.com/ml/finetune-2\"",
            "\"url\": \"https://user:secret@git.example.com/ml/finetune-2\"",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_CREDENTIALS_REJECTED);
        assert!(
            !error.message.contains("secret"),
            "credential exception: no secret echo ({})",
            error.message
        );
        // Query → url_query_rejected (D-23①).
        let json = REMOTE_JSON.replace(
            "\"url\": \"https://git.example.com/ml/finetune-2\"",
            "\"url\": \"https://git.example.com/ml/finetune-2?token=abc\"",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_QUERY_REJECTED);
    }

    #[test]
    fn source_revision_is_optional_and_length_capped() {
        let long = "x".repeat(129);
        let json = REMOTE_JSON.replace("8a22290a0c42dbcf84739d6d4c2763f877494ae0", &long);
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::MANIFEST_FIELD);
    }

    #[test]
    fn missing_projector_is_asset_role_missing() {
        let json = local_json().replace(r#" "projector": { "file": "mmproj-F16.gguf" },"#, "");
        let error = UserManifest::parse(json.as_bytes()).unwrap_err();
        // B-02: the role set {model} is incomplete — mmproj is required.
        assert_eq!(error.kind, kind::ASSET_ROLE_MISSING);
    }

    #[test]
    fn non_gguf_files_are_rejected_at_registration() {
        // B-03/D-15: AWQ/safetensors suffixes are an explicit rejection.
        for bad_file in [
            "minicpm-ocr.awq.safetensors",
            "model.bin",
            "model.GGUF", // suffix is case-sensitive per D-15 (.gguf)
        ] {
            let json = local_json().replace("mmproj-F16.gguf", bad_file);
            let manifest = UserManifest::parse(json.as_bytes()).unwrap();
            let error = manifest.validate(SourceMode::Local).unwrap_err();
            assert_eq!(error.kind, kind::ASSET_FORMAT_REJECTED, "file {bad_file}");
            assert!(error.message.contains(bad_file));
        }
    }

    #[test]
    fn unsafe_asset_paths_are_field_errors() {
        for bad in ["../escape.gguf", "a/b.gguf", "a b.gguf", "C:x.gguf"] {
            let json = local_json().replace("ft-Q8_0.gguf", bad);
            let manifest = UserManifest::parse(json.as_bytes()).unwrap();
            let error = manifest.validate(SourceMode::Local).unwrap_err();
            assert_eq!(error.kind, kind::MANIFEST_FIELD, "path {bad:?}");
        }
    }

    #[test]
    fn remote_assets_require_the_full_pin_triple() {
        // B-05: no sha256/size_bytes on a remote asset → hash_missing.
        for dropped in [
            "\"sha256\": \"7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f\",",
            "\"size_bytes\": 204987079,",
        ] {
            let json = REMOTE_JSON.replace(dropped, "");
            let manifest = parse_ok(&json);
            let error = manifest.validate(SourceMode::Remote).unwrap_err();
            assert_eq!(error.kind, kind::HASH_MISSING, "dropped {dropped}");
        }
        // source_url missing → hash_missing too (incomplete remote pin);
        // drop the PRECEDING comma so the JSON stays well-formed.
        let json = REMOTE_JSON.replace(
            ",\n            \"source_url\": \"https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf\"",
            "",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::HASH_MISSING);
    }

    #[test]
    fn malformed_declared_hashes_are_field_errors_in_both_modes() {
        let json = REMOTE_JSON.replace(
            "\"sha256\": \"7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f\"",
            "\"sha256\": \"not-a-hash\"",
        );
        let manifest = parse_ok(&json);
        assert_eq!(
            manifest.validate(SourceMode::Remote).unwrap_err().kind,
            kind::MANIFEST_FIELD
        );
        assert_eq!(
            manifest.validate(SourceMode::Local).unwrap_err().kind,
            kind::MANIFEST_FIELD
        );
    }

    #[test]
    fn asset_source_url_credential_and_query_channels_are_rejected() {
        // D-23① on the asset source_url itself.
        let json = REMOTE_JSON.replace(
            "\"source_url\": \"https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf\"",
            "\"source_url\": \"https://user:pass@git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf\"",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_CREDENTIALS_REJECTED);
        assert!(!error.message.contains("pass"), "no secret echo");
        let json = REMOTE_JSON.replace(
            "\"source_url\": \"https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf\"",
            "\"source_url\": \"https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf?X-Amz-Signature=deadbeef\"",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_QUERY_REJECTED);
        assert!(
            !error.message.contains("deadbeef"),
            "signature value never echoed: {}",
            error.message
        );
        // http asset URL → url_not_https (B-06).
        let json = REMOTE_JSON.replace(
            "\"source_url\": \"https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf\"",
            "\"source_url\": \"http://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf\"",
        );
        let error = parse_ok(&json).validate(SourceMode::Remote).unwrap_err();
        assert_eq!(error.kind, kind::URL_NOT_HTTPS);
    }

    #[test]
    fn profile_rules_vocabulary_count_and_quantization() {
        // B-04: outside the vocabulary.
        let json = local_json().replace("\"quality\"", "\"q4\"");
        let manifest = UserManifest::parse(json.as_bytes()).unwrap();
        let error = manifest.validate(SourceMode::Local).unwrap_err();
        assert_eq!(error.kind, kind::PROFILE_NAME_INVALID);
        assert!(
            error.message.contains("compact")
                && error.message.contains("balanced")
                && error.message.contains("quality")
                && error.message.contains("reference"),
            "lists the four-word vocabulary: {}",
            error.message
        );
        // Empty profile set → manifest_field (1–4 required).
        let json = local_json().replace(
            r#""profiles": {
            "quality": { "file": "ft-Q8_0.gguf", "quantization": "Q8_0" }
        }"#,
            "\"profiles\": {}",
        );
        let manifest = UserManifest::parse(json.as_bytes()).unwrap();
        let error = manifest.validate(SourceMode::Local).unwrap_err();
        assert_eq!(error.kind, kind::MANIFEST_FIELD);
        // Missing quantization on a profile → manifest_field.
        let json = local_json().replace("\"quantization\": \"Q8_0\"", "\"quantization\": \"\"");
        let manifest = UserManifest::parse(json.as_bytes()).unwrap();
        let error = manifest.validate(SourceMode::Local).unwrap_err();
        assert_eq!(error.kind, kind::MANIFEST_FIELD);
    }

    #[test]
    fn unknown_fields_are_rejected_as_manifest_schema() {
        // B-08: the manifest language stays pure data — a generation
        // parameter cannot even be expressed.
        let json = REMOTE_JSON.replace(
            "\"schema_version\": 1,",
            "\"schema_version\": 1,\n  \"temperature\": 0.7,",
        );
        let error = UserManifest::parse(json.as_bytes()).unwrap_err();
        assert_eq!(error.kind, kind::MANIFEST_SCHEMA);
        assert!(
            error.message.contains("temperature"),
            "names the offending field: {}",
            error.message
        );
    }

    #[test]
    fn redact_url_keeps_only_scheme_host_path() {
        assert_eq!(
            redact_url("https://user:secret@host.example.com/p/f.gguf?X-Amz-Signature=abc#frag"),
            "https://host.example.com/p/f.gguf"
        );
        assert_eq!(
            redact_url("https://host.example.com/p?token=x"),
            "https://host.example.com/p"
        );
        assert_eq!(redact_url(""), "");
    }

    #[test]
    fn every_registration_error_carries_rule_and_fix_annotations() {
        // B.0: all three parts present on the produced errors.
        let checks: Vec<RegistrationError> = [
            REMOTE_JSON.replace("\"schema_version\": 1", "\"schema_version\": 9"),
            REMOTE_JSON.replace("\"adapter\": \"ovisocr2\"", "\"adapter\": \"x\""),
            local_json().replace("\"quality\"", "\"q4\""),
        ]
        .iter()
        .map(|json| match UserManifest::parse(json.as_bytes()) {
            Ok(manifest) => manifest
                .validate(SourceMode::Remote)
                .expect_err("fixture must violate"),
            Err(error) => error,
        })
        .collect();
        for error in checks {
            assert!(!error.cause.is_empty(), "cause for {}", error.kind);
            assert!(!error.suggestion.is_empty(), "fix for {}", error.kind);
        }
    }
}
