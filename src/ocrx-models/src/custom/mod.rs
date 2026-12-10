//! User custom-model registration (requirement custom-ocr-model-v0.1).
//!
//! The user registry lives under the cache root
//! (`<root>/ocrx/registry/custom-models/<id>.json`, D-5) and every parse,
//! validation, and revision-derivation entry point lives in THIS crate
//! (§12 architecture check: `ocrx-inference`/`ocrx-scan` stay unaware of
//! user models — they only ever see manifest v2 and adapter ids).

pub mod check;
pub mod expand;
pub mod manifest;
pub mod registry;
pub mod transaction;

/// Failure-object `kind` vocabulary (requirement §11.2). The registration
/// and custom-model faces share the scan/install failure-object schema v1
/// (`{schema_version, code, kind, message, cause, suggestion}`), so the DSH
/// error-mapping table stays zero-adaptation.
pub mod kind {
    pub const MANIFEST_SCHEMA: &str = "manifest_schema";
    pub const MANIFEST_FIELD: &str = "manifest_field";
    pub const MODEL_ID_INVALID: &str = "model_id_invalid";
    pub const MODEL_ID_CONFLICT: &str = "model_id_conflict";
    pub const PROFILE_NAME_INVALID: &str = "profile_name_invalid";
    pub const INCOMPATIBLE_BINDING: &str = "incompatible_binding";
    pub const HASH_MISSING: &str = "hash_missing";
    pub const HASH_MISMATCH: &str = "hash_mismatch";
    pub const URL_NOT_HTTPS: &str = "url_not_https";
    pub const URL_CREDENTIALS_REJECTED: &str = "url_credentials_rejected";
    pub const URL_QUERY_REJECTED: &str = "url_query_rejected";
    pub const ASSET_FORMAT_REJECTED: &str = "asset_format_rejected";
    pub const ASSET_MISSING: &str = "asset_missing";
    pub const ASSET_PIN_MISMATCH: &str = "asset_pin_mismatch";
    pub const ASSET_ROLE_MISSING: &str = "asset_role_missing";
    pub const ASSET_SOURCE_CHANGED: &str = "asset_source_changed";
    pub const REVISION_COLLISION: &str = "revision_collision";
    pub const REGISTRY_IO: &str = "registry_io";
    pub const REGISTRY_CORRUPT: &str = "registry_corrupt";
    pub const UNKNOWN_MODEL: &str = "unknown_model";
    pub const MODEL_NOT_INSTALLED: &str = "model_not_installed";
    /// §7.3: installed files block `unregister` until `model remove` or
    /// `--force`. (Extension kind — the DSH error-mapping table adds one
    /// entry, §13.4.)
    pub const UNREGISTER_BLOCKED: &str = "unregister_blocked";
    pub const RUNTIME_LOAD_FAILED: &str = "runtime_load_failed";
}

/// One structured registration/custom-model failure (B.0 message anatomy:
/// what failed, which rule, how to fix). The CLI maps `exit_code` onto the
/// frozen code families (§10.4: manifest/binding/conflict = 4, registry IO
/// = 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationError {
    pub kind: String,
    pub message: String,
    pub cause: String,
    pub suggestion: String,
}

impl RegistrationError {
    #[must_use]
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.to_owned(),
            message: message.into(),
            cause: String::new(),
            suggestion: String::new(),
        }
    }

    /// Builder-style rule/cause/fix annotations (B.0 three-part face).
    #[must_use]
    pub fn with_rule(mut self, cause: impl Into<String>, suggestion: impl Into<String>) -> Self {
        self.cause = cause.into();
        self.suggestion = suggestion.into();
        self
    }

    /// Frozen exit-code families (§10.4): registry IO = 5, everything else
    /// in the registration face = 4.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.kind == kind::REGISTRY_IO { 5 } else { 4 }
    }
}

impl std::fmt::Display for RegistrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "kind={} {}", self.kind, self.message)
    }
}

/// Whether a user manifest registers from pinned remote URLs or from local
/// files (mode-aware field-completeness rules, §7.2-1 / D-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMode {
    /// Pinned HTTPS remote manifest: every asset must declare sha256 +
    /// size_bytes + source_url.
    Remote,
    /// Local import (`--assets`): pins may be omitted (TOFU re-hash fills
    /// them, D-10); declared pins are cross-checked against the real files
    /// BEFORE any copy.
    Local,
}

/// The frozen profile vocabulary in its fixed resolution order (D-4/D-20):
/// `auto` resolves to the FIRST DECLARED entry in THIS order — never the
/// JSON key order of the manifest.
pub const PROFILE_VOCABULARY: [&str; 4] = ["compact", "balanced", "quality", "reference"];

/// The registered protocol adapters a user manifest may bind to (§5.1-1).
pub const REGISTERED_ADAPTERS: [&str; 3] = ["ovisocr2", "ovisocr3", "paddleocr-vl"];

/// Reserved model ids a user manifest may never claim (§6.2): the builtin
/// catalog ids plus the `auto` selector keyword.
pub const RESERVED_MODEL_IDS: [&str; 4] = ["ovisocr2", "ovisocr3", "paddleocr-vl", "auto"];

/// Test-only sha256 spelling for cross-crate fixture assertions (the CLI
/// crate does not depend on ocrx-primitives). `#[doc(hidden)]`: not part
/// of the public API surface.
#[doc(hidden)]
pub fn test_sha256(bytes: &[u8]) -> String {
    ocrx_primitives::sha256(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_families_follow_the_frozen_split() {
        let io = RegistrationError::new(kind::REGISTRY_IO, "io");
        assert_eq!(io.exit_code(), 5);
        for kind in [
            kind::MANIFEST_SCHEMA,
            kind::MODEL_ID_CONFLICT,
            kind::REVISION_COLLISION,
            kind::ASSET_PIN_MISMATCH,
        ] {
            assert_eq!(RegistrationError::new(kind, "m").exit_code(), 4);
        }
    }

    #[test]
    fn vocabulary_constants_are_frozen() {
        assert_eq!(
            PROFILE_VOCABULARY,
            ["compact", "balanced", "quality", "reference"]
        );
        assert_eq!(
            REGISTERED_ADAPTERS,
            ["ovisocr2", "ovisocr3", "paddleocr-vl"]
        );
        assert_eq!(
            RESERVED_MODEL_IDS,
            ["ovisocr2", "ovisocr3", "paddleocr-vl", "auto"]
        );
    }
}
