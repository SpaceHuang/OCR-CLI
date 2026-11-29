//! On-disk user registry (requirement §7.1): one JSON entry per custom
//! model under `<cache_root>/ocrx/registry/custom-models/`. M2 fills the
//! store; M1 keeps the module wired.

use std::path::{Path, PathBuf};

/// The registry directory inside a cache root (D-5: the registry lives
/// under the cache root so clearing the cache returns a clean environment).
#[must_use]
pub fn registry_dir(cache_root: &Path) -> PathBuf {
    cache_root.join("ocrx").join("registry").join("custom-models")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_dir_sits_under_the_cache_root() {
        assert_eq!(
            registry_dir(Path::new("/cache")),
            PathBuf::from("/cache/ocrx/registry/custom-models")
        );
    }
}
