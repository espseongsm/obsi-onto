//! Embedder choice, the external adapter, and the local model's saved fingerprint.
//! Python reference: `tests/test_embedding_adapter.py`.

use serde_json::{Value, json};

use super::local::RUNTIME;
use super::*;
use crate::model_http::tests::{Canned, serve};
use crate::testing::config;

fn settings(provider: &str, url: &str, external: bool) -> Config {
    let folder = std::env::temp_dir().join(format!("obsi-embed-{}", uuid::Uuid::new_v4().simple()));
    Config {
        embedding_provider: provider.into(),
        embedding_url: url.into(),
        external_embedding: external,
        embedding_dim: 3,
        ..config(folder, None)
    }
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks(4)
        .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
        .collect()
}

#[test]
fn settings_choose_a_supported_embedder() {
    let unsupported = Config {
        embedding_model: "other/model".into(),
        ..settings("local", "", false)
    };
    assert!(create(&unsupported).is_err());
    assert!(create(&settings("other", "", false)).is_err());
    assert!(create(&settings("external", "https://example.com/v1", false)).is_err());
    assert!(create(&settings("external", "http://example.com/v1", true)).is_err());
    let external = create(&settings("external", "https://example.com/v1", true)).unwrap();
    assert!(external.ready());
    assert_eq!(
        external.key(),
        "external:https://example.com/v1:sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2:dim3:input-v1"
    );
    let local = create(&settings("local", "", false)).unwrap();
    assert!(!local.ready());
    assert_eq!(local.key(), "None:dim3:input-v1");
    let error = local.embed(&["text".into()]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Prepare the local semantic search model first."
    );
}

#[test]
fn the_external_adapter_orders_and_checks_vectors() {
    let reply = |data: Value| Canned::json(200, &json!({"data": data}));
    let (url, received) = serve(vec![
        reply(
            json!([{"index": 1, "embedding": [4, 5, 6]}, {"index": 0, "embedding": [1, 2, 3.5]}]),
        ),
        reply(json!([{"index": 0, "embedding": [1, 2]}])),
        reply(json!([{"index": 0, "embedding": [1e39, 0, 0]}])),
        Canned::json(503, &json!({})),
    ]);
    let embedder = create(&settings("external", &url, false)).unwrap();
    let texts = ["가".to_string(), "나".to_string()];
    let vectors = embedder.embed(&texts).unwrap();
    assert_eq!(
        vectors.iter().map(|v| floats(v)).collect::<Vec<_>>(),
        [vec![1.0, 2.0, 3.5], vec![4.0, 5.0, 6.0]]
    );
    for _ in 0..2 {
        let error = embedder.embed(&texts[..1]).unwrap_err();
        assert_eq!(error.to_string(), "Invalid embedding dimensions or values.");
    }
    assert!(
        embedder
            .embed(&texts[..1])
            .unwrap_err()
            .to_string()
            .contains("HTTP 503")
    );
    let requests = received.join().unwrap();
    assert_eq!(requests[0]["body"]["input"], json!(["가", "나"]));
    assert_eq!(requests[0]["body"]["model"], LOCAL_MODEL);
    assert!(
        requests[0]["authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer")
    );
}

#[test]
fn a_fingerprint_from_another_runtime_keeps_the_weights_and_changes_the_key() {
    let config = settings("local", "", false);
    let cache = config.data_dir.join("models");
    std::fs::create_dir_all(&cache).unwrap();
    let python = format!("{LOCAL_MODEL}:abc123:fastembed0.8.1");
    std::fs::write(
        cache.join("ready.json"),
        json!({"fingerprint": python, "other": 1}).to_string(),
    )
    .unwrap();
    let embedder = create(&config).unwrap();
    let expected = format!("{LOCAL_MODEL}:abc123:{RUNTIME}");
    assert_eq!(embedder.key(), format!("{expected}:dim3:input-v1"));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(cache.join("ready.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({"fingerprint": expected, "other": 1}));
    assert_eq!(create(&config).unwrap().key(), embedder.key());
    std::fs::remove_dir_all(&config.data_dir).unwrap();
}

#[test]
fn the_runtime_in_the_fingerprint_is_the_built_ort_version() {
    let version = RUNTIME.strip_prefix("ort").unwrap();
    let manifest = include_str!("../../Cargo.toml");
    assert!(
        manifest.contains(&format!("ort = {{ version = \"={version}\"")),
        "{RUNTIME}"
    );
}

/// The real model against vectors from Python fastembed. It needs the downloaded model, so it
/// runs only on request:
/// `OBSI_TEST_DATA_DIR=<data dir with models/> OBSI_TEST_VECTORS=<json> cargo test --release matches_python -- --ignored`.
/// The JSON is `{"texts": [...], "vectors": [[...], ...]}`.
#[test]
#[ignore = "needs the downloaded local model"]
fn the_local_model_matches_python_fastembed() {
    let data = std::env::var("OBSI_TEST_DATA_DIR").expect("OBSI_TEST_DATA_DIR");
    let reference: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("OBSI_TEST_VECTORS").unwrap()).unwrap(),
    )
    .unwrap();
    let embedder = create(&Config {
        embedding_dim: 384,
        ..config(data.into(), None)
    })
    .unwrap();
    embedder.prepare().unwrap();
    let texts: Vec<String> = serde_json::from_value(reference["texts"].clone()).unwrap();
    let vectors = embedder.embed(&texts).unwrap();
    let mut lowest = 1.0f64;
    for (vector, expected) in vectors.iter().zip(reference["vectors"].as_array().unwrap()) {
        let (a, b): (Vec<f64>, Vec<f64>) = (
            floats(vector).into_iter().map(f64::from).collect(),
            expected
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect(),
        );
        let dot: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        let norm = |v: &[f64]| v.iter().map(|x| x * x).sum::<f64>().sqrt();
        lowest = lowest.min(dot / (norm(&a) * norm(&b)));
    }
    println!("lowest cosine similarity: {lowest}");
    assert!(lowest > 0.9999, "{lowest}");
}
