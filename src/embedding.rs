//! The embedding boundary. The local model and the external adapter arrive in a later step.

use crate::error::{Result, invalid};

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

/// Text search only: no semantic model is prepared.
pub struct NoEmbedder;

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
        invalid("Local semantic search is not available in this version yet.")
    }
}
