//! Retrieval behavior, ported from `tests/test_search.py`.

use super::*;
use std::fs;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::indexer::Indexer;

/// Deterministic test vectors, never used to claim semantic-search quality.
pub(crate) struct FakeEmbedder;

impl Embedder for FakeEmbedder {
    fn ready(&self) -> bool {
        true
    }

    fn key(&self) -> String {
        "test-vector-v1".to_string()
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<u8>>> {
        Ok(texts
            .iter()
            .map(|text| {
                let mut vector = [0f32; 384];
                for term in search_tokens(text).split_whitespace() {
                    let hash = Sha256::digest(term.as_bytes());
                    let index = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) % 384;
                    vector[index as usize] += 1.0;
                }
                let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1.0);
                vector
                    .iter()
                    .flat_map(|value| (value / norm).to_le_bytes())
                    .collect()
            })
            .collect())
    }
}

struct Fixture {
    _folder: tempfile::TempDir,
    root: PathBuf,
    indexer: Indexer,
    search: Search,
}

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        let root = base.join("vault");
        fs::create_dir(&root).unwrap();
        let store = Arc::new(Store::open(&base.join("index.sqlite3"), 384).unwrap());
        store.put("vault", json!(root.to_str())).unwrap();
        store.put("excludes", json!(["Private"])).unwrap();
        let embedder: Arc<dyn Embedder> = Arc::new(FakeEmbedder);
        let indexer = Indexer::new(store.clone(), embedder.clone());
        let search = Search {
            store,
            embedder,
            ontology: Arc::new(Mutex::new(Ontology::new())),
        };
        Self {
            _folder: folder,
            root,
            indexer,
            search,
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

    /// Plan, retrieve, add same-note context and verify, as a question job does.
    fn ask(
        &self,
        question: &str,
        domain: &str,
        period: Option<(&str, &str)>,
        mode: &str,
    ) -> (Vec<Row>, Vec<Value>) {
        let (start, end) = period.unzip();
        let spec = plan(question, domain, start, end);
        let found = self
            .search
            .retrieve(question, &spec, mode, 12, QueryVector::Compute)
            .unwrap();
        let evidence = self.search.supplement(found.evidence, &spec).unwrap();
        (self.search.verify(evidence).unwrap().0, found.paths)
    }
}

fn routes(item: &Row) -> Vec<&str> {
    item["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

#[test]
fn all_retrieval_paths_obey_domain_and_date() {
    let mut fixture = Fixture::new();
    fixture.write(
        "2026-09-24.md",
        "## 업무\n계약 조회 개선 [[오래된]]\n\n## 투자\n계약 회사 매수 검토",
    );
    fixture.write(
        "오래된.md",
        "---\ndate: 2025-01-01\ndomain: work\n---\n계약 조회 개선",
    );
    fixture.scan();
    for mode in ["lexical", "semantic", "hybrid"] {
        let (evidence, _) = fixture.ask("계약", "work", Some(("2026-09-01", "2026-09-30")), mode);
        assert!(!evidence.is_empty(), "{mode}");
        for item in &evidence {
            assert_eq!(text(item, "path"), "2026-09-24.md");
            assert!(text(item, "domains").contains("\"work\""));
            assert!(!text(item, "text").contains("매수"));
        }
    }
}

#[test]
fn vector_search_is_real_sqlite_vec_and_rank_fusion() {
    let mut fixture = Fixture::new();
    fixture.write("업무.md", "## 업무\n고객 문의 결제 상태 조회");
    fixture.scan();
    let (evidence, _) = fixture.ask("고객 문의 결제 상태", "all", None, "semantic");
    assert!(evidence.iter().any(|item| routes(item).contains(&"의미")));
}

#[test]
fn graph_adds_explicitly_connected_context() {
    let mut fixture = Fixture::new();
    fixture.write("고객.md", "## 업무\n고객 포털 상담 [[근거]]");
    fixture.write(
        "근거.md",
        "## 업무\n인터뷰에서 계약 상태 조회가 어렵다는 의견",
    );
    fixture.scan();
    let (plain, _) = fixture.ask("포털 상담", "all", None, "lexical");
    assert!(!plain.iter().any(|item| text(item, "path") == "근거.md"));
    let (related, paths) = fixture.ask("포털 상담", "all", None, "hybrid");
    assert!(
        related
            .iter()
            .any(|item| text(item, "path") == "근거.md" && routes(item).contains(&"관계"))
    );
    assert!(!paths.is_empty());
}

#[test]
fn current_source_verification_detects_unobserved_change() {
    let mut fixture = Fixture::new();
    let file = fixture.write("노트.md", "업무 비공개 계약 근거");
    fixture.scan();
    fs::write(&file, "변경된 다른 내용").unwrap();
    let (evidence, _) = fixture.ask("계약 근거", "all", None, "lexical");
    assert!(evidence.is_empty());
    let state = fixture
        .search
        .store
        .rows("SELECT state FROM notes", [])
        .unwrap();
    assert_eq!(state[0]["state"], "pending");
}

#[test]
fn evidence_has_citation_routes_and_an_obsidian_link() {
    let mut fixture = Fixture::new();
    fixture.write(
        "폴더/계약 노트.md",
        "# 계약\n\n계약 조건 검토\n\n## 일정\n\n계약 일정 확인",
    );
    fixture.scan();
    let (evidence, _) = fixture.ask("계약 조건", "all", None, "lexical");
    let first = &evidence[0];
    assert_eq!(first["citation"], format!("S{}", first["id"]));
    assert_eq!(routes(first), ["단어"]);
    let expected = format!("{}/폴더/계약 노트.md#계약", fixture.root.display());
    assert_eq!(
        first["uri"],
        format!(
            "obsidian://open?path={}",
            utf8_percent_encode(&expected, QUOTE)
        )
    );
    assert!(text(first, "uri").contains("%2F") && !text(first, "uri").contains(' '));
    // The other passage of the same note comes as context.
    assert!(
        evidence
            .iter()
            .any(|item| routes(item) == ["같은 노트 맥락"]
                || routes(item).contains(&"단어") && text(item, "heading") == "일정")
    );
}

#[test]
fn relative_period_is_record_date_only() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(); // A Friday.
    let spec = plan_on("지난주 업무를 요약해줘", "all", None, None, today);
    assert_eq!(spec["domain"], "work");
    assert_eq!(
        (spec["start"].as_str(), spec["end"].as_str()),
        (Some("2026-11-23"), Some("2026-11-29"))
    );
    assert_eq!(spec["date_basis"], "기록일");
    assert_eq!(spec["intent"], "summarize");
    let this_week = plan_on("이번 주 기록", "all", None, None, today);
    assert_eq!(
        (this_week["start"].as_str(), this_week["end"].as_str()),
        (Some("2026-11-30"), Some("2026-12-04"))
    );
    let month = plan_on("이번 달", "all", None, None, today);
    assert_eq!(month["start"], "2026-12-01");
    let given = plan_on("지난주", "all", Some("2026-01-01"), None, today);
    assert_eq!(
        (given["start"].as_str(), given["end"].as_str()),
        (Some("2026-01-01"), None)
    );
}

#[test]
fn english_questions_plan_like_korean() {
    for (english, korean) in [
        (
            "Summarize what I recorded last week",
            "지난주 기록을 요약해줘",
        ),
        (
            "Compare my investment notes from this week",
            "이번 주 투자 기록을 비교해줘",
        ),
        (
            "How many meetings did I record today?",
            "오늘 기록한 회의는 몇 개야?",
        ),
        (
            "What connects the notes I wrote yesterday?",
            "어제 쓴 노트의 연결을 알려줘",
        ),
        ("What changed this month?", "이번 달에 무엇이 바뀌었나?"),
    ] {
        assert_eq!(
            plan(english, "all", None, None),
            plan(korean, "all", None, None),
            "{english}"
        );
    }
}

#[test]
fn english_words_inside_other_words_do_not_change_the_plan() {
    let spec = plan(
        "Please investigate why the work schedule slipped this weekend",
        "all",
        None,
        None,
    );
    assert_eq!(
        (
            &spec["intent"],
            &spec["domain"],
            &spec["start"],
            &spec["end"]
        ),
        (&json!("find"), &json!("all"), &Value::Null, &Value::Null)
    );
}

#[test]
fn fts_query_drops_particles_stop_words_and_repeats() {
    assert_eq!(fts_query("내가 회사에서는 계약을"), r#""회사" OR "계약""#);
    assert_eq!(fts_query("요약 해줘 a"), "");
    assert_eq!(
        fts_query("Contract contract 계약"),
        r#""contract" OR "계약""#
    );
}
