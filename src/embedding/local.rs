//! The default multilingual MiniLM model, run on this computer with ONNX Runtime.
//! Python reference: `Embedder` in `app/models.py` and fastembed's pooled ONNX text model:
//! the same files, tokenizer settings, batches of 16, 2 threads and mean pooling.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokenizers::{
    AddedToken, PaddingDirection, PaddingParams, PaddingStrategy, Tokenizer, TruncationDirection,
    TruncationParams,
};

use super::{Embedder, checked, vector_key};
use crate::config::{Config, LOCAL_MODEL};
use crate::error::{Error, Result, invalid};

/// The Hugging Face repository of the quantized ONNX export, pinned to one revision.
const REPOSITORY: &str = "Qdrant/paraphrase-multilingual-MiniLM-L12-v2-onnx-Q";
/// The cache folder name, as fastembed's Hugging Face download writes it.
const CACHE_FOLDER: &str = "models--qdrant--paraphrase-multilingual-MiniLM-L12-v2-onnx-Q";
const REVISION: &str = "faf4aa4225822f3bc6376869cb1164e8e3feedd0";
const MODEL_FILE: &str = "model_optimized.onnx";
/// Each file of the revision with its size and SHA-256 digest.
const FILES: [(&str, u64, &str); 5] = [
    (
        "config.json",
        673,
        "c8ec081fdad2df991bf5abbf18418fec7a5cdaa421f60ffb060a30040b8c376f",
    ),
    (
        MODEL_FILE,
        235_052_644,
        "634d0f66c29dc934c8fa72b8a4fe91dd4d420a22f1d82a241058d4316e659a99",
    ),
    (
        "special_tokens_map.json",
        964,
        "8c785abebea9ae3257b61681b4e6fd8365ceafde980c21970d001e834cf10835",
    ),
    (
        "tokenizer.json",
        17_083_009,
        "fa685fc160bbdbab64058d4fc91b60e62d207e8dc60b9af5c002c5ab946ded00",
    ),
    (
        "tokenizer_config.json",
        1416,
        "0666eebf692422757e1dddf3c9fb1ded73ba3dc726c5828671fc89e45bf3609f",
    ),
];
/// The inference runtime in the fingerprint. A new runtime gives a new vector key, so stored
/// vectors are rebuilt from the cached weights. Keep it equal to the `ort` version in Cargo.toml.
pub const RUNTIME: &str = "ort2.0.0-rc.15";
const BATCH: usize = 16;
const THREADS: usize = 2;

/// Downloads follow redirects to the Hugging Face file servers over HTTPS only. The system
/// trust store is used, so a network that inspects TLS with a company certificate still works.
static DOWNLOAD: LazyLock<ureq::Agent> = LazyLock::new(|| {
    let minute = Some(Duration::from_secs(60));
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .https_only(true)
        .tls_config(tls)
        .timeout_connect(minute)
        .timeout_recv_response(minute)
        .timeout_recv_body(Some(Duration::from_secs(1800)))
        .build()
        .into()
});

fn failed(error: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("The local semantic search model failed: {error}"))
}

struct Model {
    session: Session,
    tokenizer: Tokenizer,
    inputs: Vec<String>,
}

pub struct LocalEmbedder {
    cache: PathBuf,
    dim: usize,
    fingerprint: Mutex<Option<String>>,
    /// Also serializes preparation and inference, as the Python lock does.
    model: Mutex<Option<Model>>,
}

impl LocalEmbedder {
    pub fn new(config: &Config) -> Result<Self> {
        let cache = config.data_dir.join("models");
        let fingerprint = match fs::read(cache.join("ready.json")) {
            Ok(bytes) => current_fingerprint(&cache, &bytes)?,
            Err(_) => None,
        };
        Ok(Self {
            cache,
            dim: config.embedding_dim,
            fingerprint: Mutex::new(fingerprint),
            model: Mutex::new(None),
        })
    }

    /// The snapshot folder that the cache points to, or the pinned one.
    fn snapshot(&self) -> PathBuf {
        let repository = self.cache.join(CACHE_FOLDER);
        let pointed = fs::read_to_string(repository.join("refs/main")).unwrap_or_default();
        let revision =
            Some(pointed.trim()).filter(|text| !text.is_empty() && !text.contains(['/', '.']));
        repository
            .join("snapshots")
            .join(revision.unwrap_or(REVISION))
    }
}

/// The saved fingerprint, rewritten for this runtime when another runtime wrote it. The weights
/// are kept; only the vectors are rebuilt.
fn current_fingerprint(cache: &Path, manifest: &[u8]) -> Result<Option<String>> {
    let mut saved: Value = serde_json::from_slice(manifest).unwrap_or_default();
    let Some(fingerprint) = saved["fingerprint"].as_str().map(str::to_string) else {
        return Ok(None);
    };
    let parts: Option<(&str, &str)> = fingerprint
        .strip_prefix(LOCAL_MODEL)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| rest.split_once(':'));
    let Some((weights, _)) = parts.filter(|(_, runtime)| *runtime != RUNTIME) else {
        return Ok(Some(fingerprint));
    };
    let updated = format!("{LOCAL_MODEL}:{weights}:{RUNTIME}");
    saved["fingerprint"] = json!(updated);
    fs::write(cache.join("ready.json"), crate::pyjson::dumps(&saved))?;
    Ok(Some(updated))
}

fn file_digest(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let (mut hasher, mut chunk) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        let count = file.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        hasher.update(&chunk[..count]);
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// True when every file of the pinned revision is in `folder` with its digest.
fn complete(folder: &Path) -> bool {
    FILES
        .iter()
        .all(|(name, _, digest)| file_digest(&folder.join(name)).as_deref() == Some(*digest))
}

/// Download one file to `{name}.part`, check its size and digest, then move it into place.
fn fetch(folder: &Path, name: &str, size: u64, digest: &str) -> Result<()> {
    let url = format!("https://huggingface.co/{REPOSITORY}/resolve/{REVISION}/{name}");
    let unavailable = || {
        Error::Invalid(
            "The local semantic search model could not be downloaded. \
             Check the network connection and try again."
                .into(),
        )
    };
    let response = DOWNLOAD.get(&url).call().map_err(|_| unavailable())?;
    let mut body = response
        .into_body()
        .into_with_config()
        .limit(size + 1)
        .reader();
    let part = folder.join(format!("{name}.part"));
    let mut file = fs::File::create(&part)?;
    let (mut hasher, mut received, mut chunk) = (Sha256::new(), 0u64, vec![0u8; 1 << 16]);
    loop {
        let count = body.read(&mut chunk).map_err(|_| unavailable())?;
        if count == 0 {
            break;
        }
        received += count as u64;
        hasher.update(&chunk[..count]);
        file.write_all(&chunk[..count])?;
    }
    file.sync_all()?;
    let found: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if received != size || found != digest {
        let _ = fs::remove_file(&part);
        return invalid("The downloaded model file did not match its expected checksum.");
    }
    fs::rename(&part, folder.join(name))?;
    Ok(())
}

/// Download the pinned revision into the cache, keeping files that are already correct.
fn download(cache: &Path) -> Result<PathBuf> {
    let repository = cache.join(CACHE_FOLDER);
    let folder = repository.join("snapshots").join(REVISION);
    fs::create_dir_all(&folder)?;
    for (name, size, digest) in FILES {
        if file_digest(&folder.join(name)).as_deref() != Some(digest) {
            fetch(&folder, name, size, digest)?;
        }
    }
    fs::create_dir_all(repository.join("refs"))?;
    fs::write(repository.join("refs/main"), REVISION)?;
    Ok(folder)
}

fn read_json(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn token_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .or_else(|| value["content"].as_str())
        .map(str::to_string)
}

/// The tokenizer with fastembed's truncation, special tokens and batch-longest padding.
fn tokenizer(folder: &Path) -> Result<Tokenizer> {
    let mut tokenizer = Tokenizer::from_file(folder.join("tokenizer.json")).map_err(failed)?;
    let settings = read_json(&folder.join("tokenizer_config.json"));
    let config = read_json(&folder.join("config.json"));
    let limits =
        ["model_max_length", "max_length"].map(|key| settings[key].as_u64().filter(|n| *n > 0));
    let Some(limit) = limits.into_iter().flatten().min() else {
        return invalid("The model has no maximum input length.");
    };
    let direction = match settings["truncation_side"].as_str() {
        Some("left") => TruncationDirection::Left,
        Some("right") => TruncationDirection::Right,
        _ => tokenizer
            .get_truncation()
            .map_or(TruncationDirection::Right, |t| t.direction),
    };
    let truncation = TruncationParams {
        max_length: limit as usize,
        direction,
        ..Default::default()
    };
    tokenizer
        .with_truncation(Some(truncation))
        .map_err(failed)?;
    let mut special = Vec::new();
    for value in read_json(&folder.join("special_tokens_map.json"))
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
    {
        for item in value
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![value.clone()])
        {
            let Some(content) = token_text(&item) else {
                continue;
            };
            let flag = |key: &str| item[key].as_bool().unwrap_or(false);
            special.push(
                AddedToken::from(content, true)
                    .single_word(flag("single_word"))
                    .lstrip(flag("lstrip"))
                    .rstrip(flag("rstrip"))
                    .normalized(flag("normalized")),
            );
        }
    }
    tokenizer.add_special_tokens(&special);
    let current = tokenizer.get_padding().cloned();
    let pad_token = current
        .as_ref()
        .map(|padding| padding.pad_token.clone())
        .filter(|token| !token.is_empty());
    let Some(pad_token) = pad_token.or_else(|| token_text(&settings["pad_token"])) else {
        return invalid("The model has no padding token.");
    };
    let pad_id = match &current {
        Some(padding) => Some(padding.pad_id),
        None => config["pad_token_id"].as_u64().map(|id| id as u32),
    };
    let Some(pad_id) = pad_id.or_else(|| tokenizer.token_to_id(&pad_token)) else {
        return invalid("The model's padding token has no ID.");
    };
    let direction = match settings["padding_side"].as_str() {
        Some("left") => PaddingDirection::Left,
        Some("right") => PaddingDirection::Right,
        _ => current
            .as_ref()
            .map_or(PaddingDirection::Right, |padding| padding.direction),
    };
    tokenizer.with_padding(Some(PaddingParams {
        strategy: PaddingStrategy::BatchLongest,
        direction,
        pad_to_multiple_of: current
            .as_ref()
            .and_then(|padding| padding.pad_to_multiple_of),
        pad_id,
        pad_type_id: current.as_ref().map_or(0, |padding| padding.pad_type_id),
        pad_token,
    }));
    Ok(tokenizer)
}

fn load(folder: &Path) -> Result<Model> {
    let tokenizer = tokenizer(folder)?;
    let environment: Environment = ort::init().with_telemetry(false).build().map_err(failed)?;
    let session = Session::builder(&environment)
        .map_err(failed)?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(failed)?
        .with_intra_threads(THREADS)
        .map_err(failed)?
        .with_inter_threads(THREADS)
        .map_err(failed)?
        .commit_from_file(folder.join(MODEL_FILE))
        .map_err(failed)?;
    let inputs = session
        .inputs()
        .iter()
        .map(|input| input.name().to_string())
        .collect();
    Ok(Model {
        session,
        tokenizer,
        inputs,
    })
}

impl Model {
    /// Mean of the token vectors that the attention mask marks as real, summed in `f64`.
    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(failed)?;
        let (rows, width) = (
            encodings.len(),
            encodings.first().map_or(0, |encoding| encoding.len()),
        );
        let column = |pick: fn(&tokenizers::Encoding) -> &[u32]| -> Vec<i64> {
            encodings
                .iter()
                .flat_map(|encoding| pick(encoding).iter().map(|&id| i64::from(id)))
                .collect()
        };
        let (ids, mask) = (column(|e| e.get_ids()), column(|e| e.get_attention_mask()));
        let tensor = |values: Vec<i64>| -> Result<SessionInputValue<'static>> {
            Ok(Tensor::from_array(([rows, width], values))
                .map_err(failed)?
                .into())
        };
        let mut inputs = vec![("input_ids", tensor(ids)?)];
        if self.inputs.iter().any(|name| name == "attention_mask") {
            inputs.push(("attention_mask", tensor(mask.clone())?));
        }
        if self.inputs.iter().any(|name| name == "token_type_ids") {
            inputs.push(("token_type_ids", tensor(vec![0; rows * width])?));
        }
        let outputs = self.session.run(inputs).map_err(failed)?;
        let (shape, values) = outputs[0].try_extract_tensor::<f32>().map_err(failed)?;
        let hidden = shape.last().copied().unwrap_or(0) as usize;
        if shape.len() != 3 || values.len() != rows * width * hidden {
            return invalid("Invalid embedding dimensions or values.");
        }
        let mut pooled = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut sum = vec![0f64; hidden];
            let mut count = 0f64;
            for token in 0..width {
                if mask[row * width + token] == 0 {
                    continue;
                }
                count += 1.0;
                let start = (row * width + token) * hidden;
                for (total, value) in sum.iter_mut().zip(&values[start..start + hidden]) {
                    *total += f64::from(*value);
                }
            }
            pooled.push(
                sum.iter()
                    .map(|total| (total / count.max(1e-9)) as f32)
                    .collect(),
            );
        }
        Ok(pooled)
    }
}

impl Embedder for LocalEmbedder {
    fn ready(&self) -> bool {
        self.fingerprint.lock().is_some()
    }

    fn key(&self) -> String {
        vector_key(self.fingerprint.lock().as_deref(), self.dim)
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<u8>>> {
        if !self.ready() {
            return invalid("Prepare the local semantic search model first.");
        }
        let mut model = self.model.lock();
        if model.is_none() {
            *model = Some(load(&self.snapshot())?);
        }
        let model = model.as_mut().expect("the model was loaded above");
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH) {
            vectors.extend(model.embed(batch)?);
        }
        checked(vectors, texts.len(), self.dim)
    }

    /// Download the pinned files when they are missing or changed, load them once, and save the
    /// fingerprint: the model name, the weights digest and this runtime.
    fn prepare(&self) -> Result<()> {
        let mut model = self.model.lock();
        fs::create_dir_all(&self.cache)?;
        let current = self.snapshot();
        let folder = if complete(&current) {
            current
        } else {
            download(&self.cache)?
        };
        *model = Some(load(&folder)?);
        let weights = FILES[1].2;
        let fingerprint = format!("{LOCAL_MODEL}:{weights}:{RUNTIME}");
        let manifest = crate::pyjson::dumps(&json!({"fingerprint": fingerprint}));
        fs::write(self.cache.join("ready.json"), manifest)?;
        *self.fingerprint.lock() = Some(fingerprint);
        Ok(())
    }
}
