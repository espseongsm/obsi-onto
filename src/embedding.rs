//! Local embeddings by default; a remote endpoint needs its own explicit opt-in.
//! Python reference: `Embedder` in `app/models.py`.

mod external;
mod local;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::config::{Config, LOCAL_MODEL};
use crate::error::{Result, invalid};

pub use external::ExternalEmbedder;
pub use local::LocalEmbedder;

pub trait Embedder: Send + Sync {
    fn ready(&self) -> bool;
    /// Identifies the model, its dimensions and the input rules of the stored vectors.
    fn key(&self) -> String;
    /// One little-endian `f32` vector for each text.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<u8>>>;
    /// Download and check the model, so that `ready` becomes true.
    fn prepare(&self) -> Result<()> {
        Ok(())
    }
}

/// The embedder that the settings choose.
pub fn create(config: &Config) -> Result<Arc<dyn Embedder>> {
    if config.embedding_provider == "external" {
        return Ok(Arc::new(ExternalEmbedder::new(config)?));
    }
    if config.embedding_provider != "local" || config.embedding_model != LOCAL_MODEL {
        return invalid(
            "Local embeddings currently support the default multilingual MiniLM model.",
        );
    }
    Ok(Arc::new(LocalEmbedder::new(config)?))
}

/// The stored-vector key, as Python writes it (`None` before the model is prepared).
fn vector_key(fingerprint: Option<&str>, dim: usize) -> String {
    format!("{}:dim{dim}:input-v1", fingerprint.unwrap_or("None"))
}

/// `f32` vectors of `dim` finite values, one for each text, as little-endian bytes.
fn checked(vectors: Vec<Vec<f32>>, count: usize, dim: usize) -> Result<Vec<Vec<u8>>> {
    let valid = vectors.len() == count
        && vectors
            .iter()
            .all(|vector| vector.len() == dim && vector.iter().all(|value| value.is_finite()));
    if !valid {
        return invalid("Invalid embedding dimensions or values.");
    }
    Ok(vectors
        .iter()
        .map(|vector| {
            vector
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        })
        .collect())
}

/// Text search only: no semantic model is prepared. Used by tests.
#[cfg(test)]
pub struct NoEmbedder;

#[cfg(test)]
impl Embedder for NoEmbedder {
    fn ready(&self) -> bool {
        false
    }

    fn key(&self) -> String {
        "unavailable".to_string()
    }

    fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<u8>>> {
        invalid("Prepare the local semantic search model first.")
    }

    fn prepare(&self) -> Result<()> {
        invalid("Local semantic search is not available in this command.")
    }
}
