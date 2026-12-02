//! Download transport abstraction (plan §8.5): production uses the pinned
//! HTTPS-only curl process; tests inject a local fake — nothing touches the
//! network.

use std::path::Path;

use ocrx_inference_api::InferenceError;

/// Byte-source abstraction for asset downloads.
pub trait Transport {
    /// Downloads `url` into `destination` (a fresh `.part` path chosen by
    /// the caller). The caller verifies the hash before committing.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::Transport`] for failures;
    /// implementations must refuse non-HTTPS URLs.
    fn download(&self, url: &str, destination: &Path) -> Result<(), InferenceError>;

    /// Downloads AND reports the effective (post-redirect) URL, SANITIZED
    /// to `scheme://host/path` (requirement D-23③: the raw effective URL —
    /// whose query often carries signatures — lives only in transport
    /// memory and never enters any output face). The default keeps the
    /// plain face (no tracking) for fakes and local copies.
    ///
    /// # Errors
    ///
    /// Same categories as [`Transport::download`].
    fn download_tracked(
        &self,
        url: &str,
        destination: &Path,
    ) -> Result<Option<String>, InferenceError> {
        self.download(url, destination).map(|()| None)
    }
}

/// HTTPS-only curl production transport (same frozen flags as the legacy
/// `download_asset`: unconditional GET, no ETag, proto downgrade blocked).
/// D-6 adds the connect-timeout and stall-detection flags.
#[derive(Debug, Default, Clone, Copy)]
pub struct CurlTransport;

/// Builds the hardened curl command (D-6): unconditional GET, proto
/// downgrade blocked, 30s connect timeout, and the 60s/10KiB stall
/// tripwire. Exposed for tests and shared by the transport impl.
#[must_use]
pub fn curl_download_command(url: &str, destination: &str) -> std::process::Command {
    let mut command = std::process::Command::new("curl");
    command.args([
        "--fail",
        "--location",
        "--proto-default",
        "https",
        "--proto-redir",
        "https",
        "--silent",
        "--show-error",
        "--retry",
        "2",
        "--connect-timeout",
        "30",
        "--speed-time",
        "60",
        "--speed-limit",
        "10240",
        "--output",
        destination,
        url,
    ]);
    command
}

impl Transport for CurlTransport {
    fn download(&self, url: &str, destination: &Path) -> Result<(), InferenceError> {
        // Provenance contract (AGENTS.md): weights come only from pinned
        // HTTPS URLs; the proto flags also stop an https→http redirect
        // downgrade mid-transfer.
        if !url.starts_with("https://") {
            return Err(InferenceError::Transport(format!(
                "non-HTTPS asset source refused: {url}"
            )));
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                InferenceError::Transport(format!("unable to create destination: {error}"))
            })?;
        }
        let destination_str = destination
            .to_str()
            .ok_or_else(|| InferenceError::Transport("destination path is not UTF-8".into()))?;
        let output = curl_download_command(url, destination_str)
            .output()
            .map_err(|error| InferenceError::Transport(error.to_string()))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(InferenceError::Transport(format!(
                "curl failed with status {:?}",
                output.status.code()
            )))
        }
    }

    fn download_tracked(
        &self,
        url: &str,
        destination: &Path,
    ) -> Result<Option<String>, InferenceError> {
        // D-23③: `--write-out "%{url_effective}"` reports the FINAL
        // (post-redirect) URL on stdout; the sanitized form is the only
        // value that leaves this function — signatures in the query are
        // stripped here (B.0 credential exception).
        if !url.starts_with("https://") {
            return Err(InferenceError::Transport(format!(
                "non-HTTPS asset source refused: {url}"
            )));
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                InferenceError::Transport(format!("unable to create destination: {error}"))
            })?;
        }
        let destination_str = destination
            .to_str()
            .ok_or_else(|| InferenceError::Transport("destination path is not UTF-8".into()))?;
        let mut command = curl_download_command(url, destination_str);
        command.arg("--write-out").arg("\n%{url_effective}");
        let output = command
            .output()
            .map_err(|error| InferenceError::Transport(error.to_string()))?;
        if !output.status.success() {
            return Err(InferenceError::Transport(format!(
                "curl failed with status {:?}",
                output.status.code()
            )));
        }
        Ok(
            parse_effective_url(&String::from_utf8_lossy(&output.stdout))
                .map(|url| crate::custom::manifest::redact_url(&url)),
        )
    }
}

/// Extracts the `%{url_effective}` line from curl's stdout (the write-out
/// face is the LAST http line). Visible for tests.
#[must_use]
pub fn parse_effective_url(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .find(|line| line.starts_with("http"))
        .map(str::to_owned)
}

/// One fake route: URL prefix → controlled bytes or controlled failure.
pub type FakeRoute = (String, Result<Vec<u8>, InferenceError>);

/// In-memory fake transport for offline tests: replays controlled bytes or
/// controlled failures per URL prefix (longest matching prefix wins).
#[derive(Debug, Default)]
pub struct FakeTransport {
    pub responses: std::sync::Mutex<Vec<FakeRoute>>,
    /// URLs that were requested (asserted by tests: no implicit network).
    pub requested: std::sync::Mutex<Vec<String>>,
}

impl FakeTransport {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replays `bytes` for every URL starting with `prefix`.
    ///
    /// # Panics
    ///
    /// Only if the internal mutex is poisoned (no code path panics while
    /// holding it).
    pub fn serve(&self, prefix: &str, bytes: &[u8]) {
        self.responses
            .lock()
            .expect("fake transport lock")
            .push((prefix.to_owned(), Ok(bytes.to_vec())));
    }

    /// Fails every URL starting with `prefix`.
    ///
    /// # Panics
    ///
    /// Only if the internal mutex is poisoned (no code path panics while
    /// holding it).
    pub fn fail(&self, prefix: &str, error: InferenceError) {
        self.responses
            .lock()
            .expect("fake transport lock")
            .push((prefix.to_owned(), Err(error)));
    }

    /// URLs that went through [`Transport::download`], in request order.
    ///
    /// # Panics
    ///
    /// Only if the internal mutex is poisoned (no code path panics while
    /// holding it).
    #[must_use]
    pub fn requested_urls(&self) -> Vec<String> {
        self.requested.lock().expect("fake transport lock").clone()
    }
}

impl Transport for FakeTransport {
    fn download(&self, url: &str, destination: &Path) -> Result<(), InferenceError> {
        self.requested
            .lock()
            .expect("fake transport lock")
            .push(url.to_owned());
        let responses = self.responses.lock().expect("fake transport lock");
        // Longest matching prefix wins so `/model` never shadows `/model-extra`.
        let (_, response) = responses
            .iter()
            .filter(|(prefix, _)| url.starts_with(prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .ok_or_else(|| {
                InferenceError::Transport(format!("fake transport has no route for {url}"))
            })?;
        match response {
            Ok(bytes) => {
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| InferenceError::Transport(error.to_string()))?;
                }
                std::fs::write(destination, bytes)
                    .map_err(|error| InferenceError::Transport(error.to_string()))
            }
            Err(error) => Err(error.clone()),
        }
    }
}

/// Local copy transport (requirement D-13, review BLOCK-1 revision): serves
/// pinned local sources through the SAME staging/hash/transaction pipeline
/// as remote downloads — only the fetch differs (plain file copy, ZERO
/// network). Integrity rides the pinned sha256 like every other asset.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalCopyTransport;

impl LocalCopyTransport {
    /// Copies `dir/file` onto the staged `destination` path.
    ///
    /// # Errors
    ///
    /// [`InferenceError::MissingAsset`] when the source file is absent;
    /// [`InferenceError::Transport`] for copy failures.
    pub fn copy(&self, dir: &Path, file: &str, destination: &Path) -> Result<(), InferenceError> {
        let source = dir.join(file);
        if !source.is_file() {
            return Err(InferenceError::MissingAsset(
                source.to_string_lossy().into_owned(),
            ));
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| InferenceError::Transport(error.to_string()))?;
        }
        std::fs::copy(&source, destination)
            .map(|_| ())
            .map_err(|error| InferenceError::Transport(format!("local copy failed: {error}")))
    }
}

#[cfg(test)]
mod local_copy_tests {
    use super::*;

    #[test]
    fn effective_url_parsing_takes_the_last_http_line() {
        let stdout = "progress noise
https://cdn.example.com/model.gguf?X-Amz-Signature=secret
";
        assert_eq!(
            parse_effective_url(stdout).as_deref(),
            Some("https://cdn.example.com/model.gguf?X-Amz-Signature=secret")
        );
        // Sanitized face: the signature query never leaves transport.
        let sanitized = parse_effective_url(stdout)
            .map(|url| crate::custom::manifest::redact_url(&url))
            .unwrap();
        assert_eq!(sanitized, "https://cdn.example.com/model.gguf");
        assert!(!sanitized.contains("secret"));
        assert_eq!(
            parse_effective_url(
                "no url here
"
            ),
            None
        );
    }

    #[test]
    fn local_copy_serves_files_with_zero_network_semantics() {
        let root = std::env::temp_dir().join(format!("ocrx-local-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("model.gguf"), b"gguf-bytes").unwrap();
        let destination = root.join("staged").join("model.gguf.part");
        LocalCopyTransport
            .copy(&root, "model.gguf", &destination)
            .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"gguf-bytes");
        // Missing source → MissingAsset naming the resolved path.
        let error = LocalCopyTransport
            .copy(&root, "absent.gguf", &destination)
            .unwrap_err();
        assert!(
            matches!(error, InferenceError::MissingAsset(ref path) if path.contains("absent.gguf")),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_transport_refuses_non_https_urls_before_spawning_a_process() {
        let transport = CurlTransport;
        let destination = std::env::temp_dir().join("ocrx-curl-transport-should-not-run.part");
        let error = transport
            .download("http://example.invalid/model.gguf", &destination)
            .unwrap_err();
        assert!(matches!(error, InferenceError::Transport(detail) if detail.contains("non-HTTPS")));
        assert!(
            transport
                .download("file:///tmp/model", &destination)
                .is_err()
        );
        assert!(!destination.exists(), "no process may have run");
    }

    #[test]
    fn fake_transport_replays_bytes_and_records_requests() {
        let transport = FakeTransport::new();
        transport.serve("https://example.invalid/", b"asset-bytes");
        let destination =
            std::env::temp_dir().join(format!("ocrx-fake-transport-{}.part", std::process::id()));
        transport
            .download("https://example.invalid/model.gguf", &destination)
            .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"asset-bytes");
        assert_eq!(
            transport.requested_urls(),
            vec!["https://example.invalid/model.gguf".to_owned()]
        );
        let _ = std::fs::remove_file(destination);
    }

    #[test]
    fn fake_transport_surfaces_controlled_failures_and_unknown_routes() {
        let transport = FakeTransport::new();
        transport.fail(
            "https://fail.invalid/",
            InferenceError::Transport("boom".into()),
        );
        let destination = std::env::temp_dir().join("ocrx-fake-transport-fail.part");
        match transport.download("https://fail.invalid/model", &destination) {
            Err(InferenceError::Transport(detail)) => assert_eq!(detail, "boom"),
            other => panic!("expected transport failure, got {other:?}"),
        }
        assert!(
            transport
                .download("https://unrouted.invalid/model", &destination)
                .is_err()
        );
    }
}
