//! Indexing behavior, ported from the Python tests in `tests/test_indexing.py`.

use super::*;
use std::fs;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Deterministic test vectors, never used to claim semantic-search quality.
struct FakeEmbedder {
    key: Mutex<String>,
    calls: AtomicUsize,
    after_embed: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Embedder for FakeEmbedder {
    fn ready(&self) -> bool {
        true
    }

    fn key(&self) -> String {
        self.key.lock().unwrap().clone()
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<u8>>> {
        self.calls.fetch_add(texts.len(), Ordering::SeqCst);
        if let Some(action) = &*self.after_embed.lock().unwrap() {
            action();
        }
        let vector = |text: &String| {
            let mut values = [0f32; 4];
            values[text.len() % 4] = 1.0;
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
        Ok(texts.iter().map(vector).collect())
    }
}

struct Fixture {
    _folder: tempfile::TempDir,
    root: PathBuf,
    store: Arc<Store>,
    embedder: Arc<FakeEmbedder>,
    indexer: Indexer,
}

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        let root = base.join("vault");
        fs::create_dir(&root).unwrap();
        let store = Arc::new(Store::open(&base.join("index.sqlite3"), 4).unwrap());
        store.put("vault", json!(root.to_str())).unwrap();
        store.put("excludes", json!(["Private"])).unwrap();
        let embedder = Arc::new(FakeEmbedder {
            key: Mutex::new("test-vector-v1".to_string()),
            calls: AtomicUsize::new(0),
            after_embed: Mutex::new(None),
        });
        let indexer = Indexer::new(store.clone(), embedder.clone());
        Self {
            _folder: folder,
            root,
            store,
            embedder,
            indexer,
        }
    }

    fn write(&self, path: &str, text: &str) -> PathBuf {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    }

    fn scan(&mut self) {
        self.indexer.reconcile(None, false).unwrap();
    }

    fn update(&mut self, paths: &[&str]) {
        let paths: BTreeSet<String> = paths.iter().map(|path| path.to_string()).collect();
        self.indexer.reconcile(Some(&paths), false).unwrap();
    }

    fn rows(&self, sql: &str) -> Vec<Row> {
        self.store.rows(sql, []).unwrap()
    }

    fn calls(&self) -> usize {
        self.embedder.calls.load(Ordering::SeqCst)
    }
}

#[test]
fn unchanged_scan_has_zero_content_reads_and_embedding_calls() {
    let mut fixture = Fixture::new();
    fixture.write("노트.md", "# 업무\n\n계약 검토를 진행했다.");
    fixture.write("Private/비밀.md", "제외");
    fixture.scan();
    assert!(fixture.calls() > 0);
    assert_eq!(
        fixture
            .rows("SELECT path FROM notes WHERE state='ready'")
            .len(),
        1
    );
    assert_eq!(fixture.rows("SELECT rowid FROM vectors").len(), 2);
    fixture.scan();
    assert_eq!(fixture.indexer.metrics["body_reads"], 0);
    assert_eq!(fixture.indexer.metrics["embedding_calls"], 0);
    assert_eq!(fixture.indexer.metrics["files_checked"], 1);
}

#[test]
fn repeated_saves_reuse_vectors_and_overwrite_keeps_note_id() {
    let mut fixture = Fixture::new();
    let file = fixture.write("일지.md", "# 업무\n\n결제 조회 작업");
    fixture.scan();
    let original = fixture.rows("SELECT * FROM notes").remove(0);
    let calls = fixture.calls();
    fs::write(&file, fs::read(&file).unwrap()).unwrap();
    fixture.scan();
    assert_eq!(fixture.calls(), calls);
    fs::remove_file(&file).unwrap();
    fs::write(&file, "# 업무\n\n계약 조회 작업").unwrap();
    fixture.update(&["일지.md"]);
    let current = fixture.rows("SELECT * FROM notes").remove(0);
    assert_eq!(current["id"], original["id"]);
    assert_eq!(
        current["revision"],
        json!(original["revision"].as_i64().unwrap() + 1)
    );
    assert!(
        fixture
            .rows("SELECT id FROM sections WHERE text LIKE '%결제%'")
            .is_empty()
    );
    assert_eq!(fixture.rows("SELECT rowid FROM words").len(), 2);
}

#[test]
fn an_event_checks_a_file_with_the_same_size_and_timestamp() {
    let mut fixture = Fixture::new();
    let file = fixture.write("일지.md", "첫째 생각");
    fixture.scan();
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, "둘째 생각").unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fixture.scan();
    assert_eq!(fixture.indexer.metrics["body_reads"], 0);
    fixture.update(&["일지.md"]);
    assert_eq!(
        fixture.rows("SELECT text FROM sections")[0]["text"],
        "둘째 생각"
    );
}

#[test]
fn rename_keeps_the_id_and_rechecks_incoming_links() {
    let mut fixture = Fixture::new();
    let file = fixture.write("대상.md", "# 업무\n\n회의 결정");
    fixture.write("연결.md", "[[대상]]");
    fixture.scan();
    assert_eq!(
        fixture.rows("SELECT status FROM links")[0]["status"],
        "resolved"
    );
    let old = fixture
        .rows("SELECT id FROM notes WHERE path='대상.md'")
        .remove(0);
    fs::rename(&file, file.with_file_name("이동.md")).unwrap();
    fixture.update(&["대상.md", "이동.md"]);
    assert_eq!(
        fixture.rows("SELECT id FROM notes WHERE path='이동.md'")[0]["id"],
        old["id"]
    );
    assert_eq!(
        fixture.rows("SELECT status FROM links")[0]["status"],
        "unresolved"
    );
    fs::remove_file(file.with_file_name("이동.md")).unwrap();
    fixture.scan();
    assert_eq!(fixture.rows("SELECT path FROM notes").len(), 1);
    assert_eq!(fixture.rows("SELECT rowid FROM words").len(), 1);
}

#[test]
fn a_source_changed_during_embedding_cannot_publish() {
    let mut fixture = Fixture::new();
    let file = fixture.write("노트.md", "첫 번째 원문");
    *fixture.embedder.after_embed.lock().unwrap() =
        Some(Box::new(move || fs::write(&file, "새로운 원문").unwrap()));
    fixture.scan();
    assert_eq!(fixture.rows("SELECT state FROM notes")[0]["state"], "error");
    assert!(fixture.rows("SELECT id FROM sections").is_empty());
}

#[test]
fn placeholders_and_broken_yaml_do_not_block_other_notes() {
    let mut fixture = Fixture::new();
    fixture.write(".일지.md.icloud", "placeholder");
    fixture.write("broken.md", "---\naliases: [broken\n---\n잘못된 YAML");
    fixture.write("valid.md", "올바른 원문");
    fixture.scan();
    let states: Vec<(String, String)> = fixture
        .rows("SELECT path,state FROM notes ORDER BY path")
        .iter()
        .map(|note| {
            (
                text(note, "path").to_string(),
                text(note, "state").to_string(),
            )
        })
        .collect();
    let expected = [
        ("broken.md", "error"),
        ("valid.md", "ready"),
        ("일지.md", "error"),
    ];
    assert_eq!(states.len(), 3);
    for ((path, state), expected) in states.iter().zip(expected) {
        assert_eq!((path.as_str(), state.as_str()), expected);
    }
    assert_eq!(fixture.indexer.metrics["body_reads"], 3);
}

#[test]
fn a_model_change_rebuilds_vectors_and_keeps_passage_ids() {
    let mut fixture = Fixture::new();
    fixture.write("노트.md", "업무 결제 확인");
    fixture.scan();
    let before = fixture.rows("SELECT id,revision FROM sections");
    *fixture.embedder.key.lock().unwrap() = "test-vector-v2".to_string();
    fixture.scan();
    assert_eq!(
        fixture.rows("SELECT vector_state FROM notes")[0]["vector_state"],
        "test-vector-v2"
    );
    assert_eq!(fixture.rows("SELECT id,revision FROM sections"), before);
    assert_eq!(fixture.rows("SELECT rowid FROM vectors").len(), 1);
    assert_eq!(fixture.rows("SELECT key FROM embeddings").len(), 2);
}

#[test]
fn a_review_stays_with_an_unchanged_passage_only() {
    let mut fixture = Fixture::new();
    let file = fixture.write("노트.md", "## 결정\n유지되는 문단\n\n## 계획\n바뀌는 문단");
    fixture.scan();
    fixture
        .store
        .with(|db| {
            db.execute_batch(
                "INSERT INTO candidates(section_id,revision,kind,topic,quote,status) \
                 SELECT id,revision,'Claim',heading,text,'accepted' FROM sections",
            )?;
            Ok(())
        })
        .unwrap();
    fs::write(&file, "## 결정\n유지되는 문단\n\n## 계획\n새 문단").unwrap();
    fixture.update(&["노트.md"]);
    let kept = fixture.rows(
        "SELECT c.topic,c.status,c.revision,s.text FROM candidates c \
         JOIN sections s ON s.id=c.section_id",
    );
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["topic"], "결정");
    assert_eq!(kept[0]["revision"], 2);
    assert_eq!(kept[0]["status"], "accepted");
}
