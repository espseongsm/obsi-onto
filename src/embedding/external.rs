//! An OpenAI-compatible `/embeddings` endpoint, used only after an explicit opt-in.

use serde_json::{Value, json};

use super::{Embedder, checked, vector_key};
use crate::config::Config;
use crate::endpoint::validate_endpoint;
use crate::error::{Result, invalid};
use crate::model_http::{EMBEDDING_RESPONSE_BYTES, Failure, post_json};

pub struct ExternalEmbedder {
    url: String,
    model: String,
    dim: usize,
    authorization: String,
    fingerprint: String,
}

impl ExternalEmbedder {
    pub fn new(config: &Config) -> Result<Self> {
        validate_endpoint(&config.embedding_url, config.external_embedding)?;
        let key = std::env::var("OBSI_EMBED_API_KEY").unwrap_or_default();
        Ok(Self {
            url: format!("{}/embeddings", config.embedding_url.trim_end_matches('/')),
            model: config.embedding_model.clone(),
            dim: config.embedding_dim,
            authorization: format!("Bearer {key}"),
            fingerprint: format!(
                "external:{}:{}",
                config.embedding_url, config.embedding_model
            ),
        })
    }
}

/// The vectors of an OpenAI-compatible reply, in input order.
fn vectors(reply: &Value) -> Option<Vec<Vec<f32>>> {
    let mut items: Vec<(i64, &Value)> = reply["data"]
        .as_array()?
        .iter()
        .map(|item| Some((item["index"].as_i64()?, &item["embedding"])))
        .collect::<Option<_>>()?;
    items.sort_by_key(|(index, _)| *index);
    items
        .into_iter()
        .map(|(_, embedding)| {
            let values = embedding.as_array()?;
            values
                .iter()
                .map(|value| value.as_f64().map(|number| number as f32))
                .collect()
        })
        .collect()
}

impl Embedder for ExternalEmbedder {
    fn ready(&self) -> bool {
        true
    }

    fn key(&self) -> String {
        vector_key(Some(&self.fingerprint), self.dim)
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<u8>>> {
        let payload = json!({"model": self.model, "input": texts});
        let reply = post_json(
            &self.url,
            &payload,
            &self.authorization,
            EMBEDDING_RESPONSE_BYTES,
        )
        .or_else(|failure| match failure {
            Failure::Status(code) => invalid(&format!("The embedding model returned HTTP {code}.")),
            Failure::Invalid(message) => invalid(&message),
            Failure::Url | Failure::Network => invalid("The embedding model did not respond."),
        })?;
        match vectors(&reply) {
            Some(vectors) => checked(vectors, texts.len(), self.dim),
            None => invalid("Invalid embedding dimensions or values."),
        }
    }
}
