//! Graph views, ported from `tests/test_graph.py` and `tests/test_graph_overview.py`.

use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use crate::embedding::NoEmbedder;
use crate::indexer::{Indexer, invalidate};

struct Fixture {
    _folder: tempfile::TempDir,
    root: PathBuf,
    store: Arc<Store>,
    ontology: Mutex<Ontology>,
}

impl Fixture {
    fn new(notes: &[(&str, &str)]) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        let root = base.join("vault");
        fs::create_dir(&root).unwrap();
        for (path, body) in notes {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, body).unwrap();
        }
        let store = Arc::new(Store::open(&base.join("index.sqlite3"), 4).unwrap());
        store.put("vault", json!(root.to_str())).unwrap();
        store.put("excludes", json!(["Private"])).unwrap();
        Indexer::new(store.clone(), Arc::new(NoEmbedder))
            .reconcile(None, false)
            .unwrap();
        Self {
            _folder: folder,
            root,
            store,
            ontology: Mutex::new(Ontology::new()),
        }
    }

    fn view(&self, query: &str) -> Value {
        graph_view(&self.ontology, &self.store, Some(&self.root), None, query).unwrap()
    }

    fn overview(&self) -> Value {
        graph_overview(&self.ontology, &self.store, Some(&self.root)).unwrap()
    }
}

fn nodes(data: &Value) -> HashMap<String, Value> {
    data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| (text_of(node, "id"), node.clone()))
        .collect()
}

fn edges<'a>(data: &'a Value, kind: &str) -> Vec<&'a Value> {
    data["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["kind"] == kind)
        .collect()
}

#[test]
fn graph_has_real_links_anchor_provenance_and_no_similarity_edges() {
    let fixture = Fixture::new(&[
        ("기업.md", "## 분석\n\n현금흐름 확인"),
        (
            "생각.md",
            "---\ncompany: A기업\ntags: [투자]\n---\n판단 [[기업#분석]]",
        ),
        ("미해결.md", "[[없는노트]] [[기업#없는제목]]"),
    ]);
    let data = fixture.view("판단");
    let found = nodes(&data);
    let links = edges(&data, "linksTo");
    assert_eq!(links.len(), 1);
    let (source, target) = (
        &found[&text_of(links[0], "source")],
        &found[&text_of(links[0], "target")],
    );
    assert_eq!(source["path"], "생각.md");
    assert_eq!(source["matched"], true);
    assert_eq!(target["path"], "기업.md");
    assert_eq!(target["excerpt"], "현금흐름 확인");
    assert_eq!(
        (target["start"].as_i64(), target["end"].as_i64()),
        (Some(3), Some(3))
    );
    assert_eq!(target["revision"], 1);
    assert!(text_of(target, "uri").starts_with("obsidian://open?"));
    for edge in data["edges"].as_array().unwrap() {
        assert!(
            ["contains", "taggedWith", "linksTo", "about"]
                .contains(&edge["kind"].as_str().unwrap())
        );
    }
}

#[test]
fn only_reviewed_current_thoughts_are_shown() {
    let fixture = Fixture::new(&[("일지.md", "A기업의 현금흐름을 확인하자")]);
    let section = fixture
        .store
        .rows("SELECT * FROM sections", [])
        .unwrap()
        .remove(0);
    fixture
        .store
        .with(|db| {
            Ok(db.execute(
                "INSERT INTO candidates(id,section_id,revision,kind,topic,quote,activity_state) \
                 VALUES(1,?,?,'Claim','A기업',?,'unknown')",
                (
                    section["id"].as_i64(),
                    section["revision"].as_i64(),
                    text(&section, "text"),
                ),
            )?)
        })
        .unwrap();
    assert!(
        !nodes(&fixture.view(""))
            .values()
            .any(|n| n["kind"] == "Claim")
    );
    fixture
        .store
        .transaction(|db| {
            db.execute("UPDATE candidates SET status='accepted'", [])?;
            crate::storage::put(db, "generation", json!(99))
        })
        .unwrap();
    let data = fixture.view("A기업");
    let claim = nodes(&data)
        .into_values()
        .find(|n| n["kind"] == "Claim")
        .unwrap();
    assert_eq!(claim["section_id"], section["id"]);
    assert_eq!(claim["excerpt"], section["text"]);
    assert_eq!(claim["activity_state"], "unknown");
    assert!(
        data["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["source"] == claim["id"] && e["origin"] == "user_review")
    );
    invalidate(&fixture.store, Some(&["일지.md".to_string()])).unwrap();
    assert!(fixture.view("")["nodes"].as_array().unwrap().is_empty());
}

#[test]
fn bounded_graph_and_no_match() {
    let body: Vec<String> = (0..90)
        .map(|i| format!("## 문단 {i}\n\n본문 {i}"))
        .collect();
    let fixture = Fixture::new(&[("노트.md", &body.join("\n\n"))]);
    let data = fixture.view("");
    assert_eq!(data["nodes"].as_array().unwrap().len(), MAX_NODES);
    assert!(data["omitted_nodes"].as_u64().unwrap() > 0);
    assert!(data["edges"].as_array().unwrap().len() <= MAX_EDGES);
    let ids = nodes(&data);
    assert!(data["edges"].as_array().unwrap().iter().all(
        |e| ids.contains_key(&text_of(e, "source")) && ids.contains_key(&text_of(e, "target"))
    ));
    assert!(
        fixture.view("존재하지않음")["nodes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn answer_graph_keeps_only_the_verified_scope() {
    let fixture = Fixture::new(&[
        (
            "2026-09-24.md",
            "## 업무\n\n고객 결제 개선 [[오래된]]\n\n## 투자\n\n기업 매수",
        ),
        ("오래된.md", "---\ndate: 2020-01-01\n---\n고객 결제"),
    ]);
    let rows = fixture
        .store
        .rows(
            "SELECT * FROM sections WHERE instr(text, '고객 결제 개선') > 0",
            [],
        )
        .unwrap();
    let mut evidence = rows[0].clone();
    evidence.insert("citation".into(), json!(format!("S{}", evidence["id"])));
    evidence.insert("routes".into(), json!(["단어"]));
    let data = graph_view(
        &fixture.ontology,
        &fixture.store,
        Some(&fixture.root),
        Some(&[evidence.clone()]),
        "",
    )
    .unwrap();
    assert_eq!(data["scope"], "answer");
    let found = nodes(&data);
    let sections: Vec<&Value> = found.values().filter(|n| n["kind"] == "Section").collect();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["citation"], evidence["citation"]);
    assert_eq!(sections[0]["matched"], true);
    assert_eq!(sections[0]["evidence"], true);
    assert!(
        !found
            .values()
            .any(|n| n["path"] == "오래된.md" || text_of(n, "excerpt").contains("매수"))
    );
    assert!(edges(&data, "linksTo").is_empty());
}

#[test]
fn invalidation_removes_incoming_link_to_pending_note() {
    let fixture = Fixture::new(&[("출처.md", "근거 [[대상]]"), ("대상.md", "대상 내용")]);
    assert_eq!(edges(&fixture.view(""), "linksTo").len(), 1);
    invalidate(&fixture.store, Some(&["대상.md".to_string()])).unwrap();
    let data = fixture.view("");
    assert!(edges(&data, "linksTo").is_empty());
    assert!(!nodes(&data).values().any(|n| n["path"] == "대상.md"));
}

#[test]
fn overview_keeps_ready_notes_and_folds_links_tags_and_topics() {
    let fixture = Fixture::new(&[
        ("대상.md", "## 분석\n\n근거"),
        (
            "출처.md",
            "---\nproject: 프로젝트\ntags: [개발]\n---\n[[대상#분석]]\n\n[[대상]]",
        ),
        ("미해결.md", "[[없는노트]]"),
        ("Private/제외.md", "비공개"),
    ]);
    let data = fixture.overview();
    assert_eq!(
        (data["scope"].as_str(), data["projection"].as_str()),
        (Some("overview"), Some("notes"))
    );
    assert_eq!(data["total_notes"], 3);
    let found = nodes(&data);
    let links = edges(&data, "linksTo");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["support_count"], 2);
    assert_eq!(found[&text_of(links[0], "source")]["path"], "출처.md");
    assert_eq!(found[&text_of(links[0], "target")]["path"], "대상.md");
    let kinds: HashSet<&str> = found
        .values()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, HashSet::from(["Note", "Tag", "Topic"]));
    assert!(
        data["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| found[&text_of(e, "source")]["kind"] == "Note")
    );
    invalidate(&fixture.store, Some(&["대상.md".to_string()])).unwrap();
    assert!(edges(&fixture.overview(), "linksTo").is_empty());
}

#[test]
fn empty_overview_has_no_phantom_nodes() {
    let fixture = Fixture::new(&[]);
    let data = fixture.overview();
    assert!(
        data["nodes"].as_array().unwrap().is_empty()
            && data["edges"].as_array().unwrap().is_empty()
    );
    assert_eq!(data["total_notes"], 0);
}
