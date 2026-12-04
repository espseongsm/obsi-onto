//! Local storage and independent, explicit model opt-ins.

use std::env;
use std::path::{Path, PathBuf};

use crate::error::{Result, invalid};

/// The project folder, which holds `web/` and `examples/vault`.
pub const ROOT: &str = env!("CARGO_MANIFEST_DIR");

pub const LOCAL_MODEL: &str = "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2";

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub debounce: f64,
    pub reconcile_seconds: f64,
    pub embedding_provider: String,
    pub embedding_model: String,
    pub embedding_dim: usize,
    pub embedding_url: String,
    pub external_embedding: bool,
    pub generation_url: String,
    pub generation_model: String,
    pub external_generation: bool,
    pub external_suggestions: bool,
}

fn text(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_string())
}

fn enabled(name: &str) -> bool {
    env::var(name).is_ok_and(|value| value == "1")
}

/// An absolute path with symbolic links resolved when the path exists.
pub fn resolve(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

pub fn data_home() -> PathBuf {
    let raw = text("OBSI_DATA_DIR", "~/Library/Application Support/obsi-onto");
    let home = text("HOME", "");
    let expanded = match raw.strip_prefix("~/") {
        Some(rest) => Path::new(&home).join(rest),
        None => PathBuf::from(raw),
    };
    resolve(&expanded)
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let Ok(embedding_dim) = text("OBSI_EMBED_DIM", "384").parse() else {
            return invalid("OBSI_EMBED_DIM must be a whole number.");
        };
        Ok(Self {
            data_dir: data_home(),
            debounce: 2.0,
            reconcile_seconds: 1800.0,
            embedding_provider: text("OBSI_EMBEDDING", "local"),
            embedding_model: text("OBSI_EMBED_MODEL", LOCAL_MODEL),
            embedding_dim,
            embedding_url: text("OBSI_EMBED_URL", ""),
            external_embedding: enabled("OBSI_ALLOW_EXTERNAL_EMBEDDING"),
            generation_url: text("OBSI_LLM_URL", ""),
            generation_model: text("OBSI_LLM_MODEL", ""),
            external_generation: enabled("OBSI_ALLOW_EXTERNAL_GENERATION"),
            external_suggestions: enabled("OBSI_ALLOW_EXTERNAL_SUGGESTIONS"),
        })
    }

    pub fn validate_storage(&self, vault: Option<&Path>) -> Result<()> {
        let cloud = ["Mobile Documents", "CloudStorage", "com~apple~CloudDocs"];
        if self
            .data_dir
            .iter()
            .any(|part| cloud.iter().any(|name| part == *name))
        {
            return invalid(
                "The index folder must be outside iCloud and other cloud-synced folders.",
            );
        }
        if vault.is_some_and(|vault| self.data_dir.starts_with(vault)) {
            return invalid("The index folder must be outside the vault.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(data_dir: &str) -> Config {
        Config {
            data_dir: PathBuf::from(data_dir),
            ..Config::from_env().unwrap()
        }
    }

    #[test]
    fn rejects_cloud_and_vault_folders() {
        assert!(
            config("/Users/a/Library/Mobile Documents/x")
                .validate_storage(None)
                .is_err()
        );
        assert!(
            config("/vault/data")
                .validate_storage(Some(Path::new("/vault")))
                .is_err()
        );
        assert!(
            config("/data")
                .validate_storage(Some(Path::new("/vault")))
                .is_ok()
        );
    }
}
