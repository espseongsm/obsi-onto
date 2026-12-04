//! The projection, its checks and the graph expansion of `app/ontology.py`.
//! `scripts/parity.py` compares the full graph with the Python graph.

use super::*;
use std::fs;
use std::sync::Arc;

use crate::embedding::NoEmbedder;
use crate::indexer::Indexer;

struct Fixture {
    _folder: tempfile::TempDir,
    store: Arc<Store>,
}

impl Fixture {
    /// A vault with a frontmatter topic, a tag, a heading link and an external link.
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        let root = base.join("vault");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("A.md"),
            "---\ntopics: \"[[주제 A]]\"\n---\n# A\n\n근거 #태그 [[B#목표]] [외부](https://example.com/a)\n",
        )
        .unwrap();
        fs::write(root.join("B.md"), "# B\n\n## 목표\n목표 문단\n").unwrap();
        let store = Arc::new(Store::open(&base.join("index.sqlite3"), 4).unwrap());
        store.put("vault", json!(root.to_str())).unwrap();
        Indexer::new(store.clone(), Arc::new(NoEmbedder))
            .reconcile(None, false)
            .unwrap();
        Self {
            _folder: folder,
            store,
        }
    }

    /// The ID of the active passage of `path` whose text contains `needle`.
    fn section(&self, path: &str, needle: &str) -> i64 {
        let found = self
            .store
            .rows(
                "SELECT s.id FROM sections s JOIN notes n ON n.id=s.note_id \
                 WHERE n.path=? AND instr(s.text, ?) > 0 ORDER BY s.start LIMIT 1",
                [path, needle],
            )
            .unwrap();
        found[0]["id"].as_i64().unwrap()
    }

    fn note(&self, path: &str) -> String {
        let found = self
            .store
            .rows("SELECT id FROM notes WHERE path=?", [path])
            .unwrap();
        entity("note", text(&found[0], "id"))
    }

    fn publish(&self, sql: &str) {
        self.store
            .transaction(|db| {
                db.execute_batch(sql)?;
                let generation = storage::get(db, "generation")?
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0);
                storage::put(db, "generation", json!(generation + 1))
            })
            .unwrap();
    }
}

fn has(graph: &Graph, subject: &str, predicate: &str, object: Term) -> bool {
    graph.has(&iri(subject.to_string()), predicate, &object)
}

#[test]
fn projects_notes_passages_topics_tags_links_and_sources() {
    let fixture = Fixture::new();
    let mut ontology = Ontology::new();
    ontology.refresh(&fixture.store).unwrap();
    assert!(ontology.version > 0);
    assert_eq!(ontology.validation["report"], CONFORMS);
    let graph = &ontology.graph;
    let (a, b) = (fixture.note("A.md"), fixture.note("B.md"));
    let front = entity("section", fixture.section("A.md", "topics:"));
    let body = entity("section", fixture.section("A.md", "근거"));
    let goal = entity("section", fixture.section("B.md", "목표 문단"));

    assert!(has(graph, &a, RDFS_LABEL, Term::Text("A".into())));
    assert!(has(graph, &a, &o("path"), Term::Text("A.md".into())));
    assert!(has(graph, &b, &o("contains"), iri(goal.clone())));
    let start = fixture.store.rows(
        "SELECT start FROM sections WHERE instr(text, '근거') > 0",
        [],
    );
    let start = start.unwrap()[0]["start"].as_i64().unwrap();
    assert!(has(graph, &body, &o("startLine"), Term::Integer(start)));
    let topic = format!("{N}topic/%EC%A3%BC%EC%A0%9C%20A");
    assert!(has(graph, &front, &o("about"), iri(topic.clone())));
    assert!(has(
        graph,
        &topic,
        &o("topicKind"),
        Term::Text("topics".into())
    ));
    assert!(has(
        graph,
        &body,
        &o("taggedWith"),
        iri(format!("{N}tag/%ED%83%9C%EA%B7%B8"))
    ));
    assert!(has(graph, &body, &o("linksTo"), iri(b.clone())));
    let relation = graph
        .subjects(&o("source"), &iri(body.clone()))
        .find(|node| graph.has(node, RDF_TYPE, &iri(o("Relation"))))
        .unwrap();
    assert!(graph.has(relation, &o("targetSection"), &iri(goal.clone())));
    let external = graph
        .subjects(&o("url"), &Term::Text("https://example.com/a".into()))
        .next()
        .unwrap();
    assert!(graph.has(external, &o("verified"), &Term::Boolean(false)));
    assert!(graph.has(external, &o("source"), &iri(body)));
}

#[test]
fn reviewed_claims_and_neighbors_follow_python() {
    let fixture = Fixture::new();
    let (body, goal) = (
        fixture.section("A.md", "근거"),
        fixture.section("B.md", "목표 문단"),
    );
    fixture.publish(&format!(
        "INSERT INTO candidates(section_id,revision,kind,topic,quote,event_date,activity_state,status)
         VALUES({goal},1,'Activity','주제 A','목표 문단','2026-09-01','done','accepted'),
               ({goal},1,'Claim','숨김','목표 문단',NULL,NULL,'pending');"
    ));
    let mut ontology = Ontology::new();
    ontology.refresh(&fixture.store).unwrap();
    let graph = &ontology.graph;
    let claims: Vec<&Term> = graph
        .subjects(&o("source"), &iri(entity("section", goal)))
        .collect();
    assert_eq!(claims.len(), 1, "only accepted candidates are projected");
    assert!(graph.has(claims[0], RDF_TYPE, &iri(o("Activity"))));
    assert!(graph.has(claims[0], &o("eventDate"), &Term::Text("2026-09-01".into())));

    let paths = ontology.neighbors(&fixture.store, &[body, goal]).unwrap();
    let found: Vec<(i64, i64, &str)> = paths
        .iter()
        .map(|path| (path.from, path.section_id, path.via.as_str()))
        .collect();
    let b = fixture.note("B.md");
    let topic = format!("{N}topic/%EC%A3%BC%EC%A0%9C%20A");
    // The body links to the goal passage; the goal is linked from the body and shares a topic
    // with its own reviewed activity.
    assert!(found.contains(&(body, goal, b.as_str())));
    assert!(found.contains(&(goal, body, b.as_str())));
    assert!(found.contains(&(goal, goal, topic.as_str())));
}

#[test]
fn failed_checks_keep_the_previous_graph() {
    let fixture = Fixture::new();
    let mut ontology = Ontology::new();
    ontology.refresh(&fixture.store).unwrap();
    let (version, triples) = (ontology.version, ontology.graph.len());
    fixture.publish("UPDATE sections SET start=0 WHERE start=1");
    let error = ontology.refresh(&fixture.store).unwrap_err().to_string();
    assert!(
        error.starts_with("Relationship provenance validation failed: "),
        "{error}"
    );
    assert!(error.contains("o:startLine: wrong value 0"), "{error}");
    assert_eq!((ontology.version, ontology.graph.len()), (version, triples));
}

#[test]
fn same_generation_is_not_projected_again() {
    let fixture = Fixture::new();
    let mut ontology = Ontology::new();
    ontology.refresh(&fixture.store).unwrap();
    // Without a new generation, a changed row is not read: the published graph stays.
    fixture
        .store
        .with(|db| Ok(db.execute("UPDATE notes SET title='새 제목'", [])?))
        .unwrap();
    ontology.refresh(&fixture.store).unwrap();
    let a = fixture.note("A.md");
    assert!(has(&ontology.graph, &a, RDFS_LABEL, Term::Text("A".into())));
}

#[test]
fn topic_and_tag_names_use_python_quote() {
    assert_eq!(
        quoted("topic", "프로젝트 B/x~_.-"),
        format!("{N}topic/%ED%94%84%EB%A1%9C%EC%A0%9D%ED%8A%B8%20B%2Fx~_.-")
    );
    assert_eq!(literal(&Value::Null), Term::Text("None".into()));
}

#[test]
fn classes_are_the_classes_of_schema_ttl() {
    let file = include_str!("../../ontology/schema.ttl");
    let names: Vec<&str> = regex::Regex::new(r"o:(\w+) a rdfs:Class")
        .unwrap()
        .captures_iter(file)
        .map(|found| found.get(1).unwrap().as_str())
        .collect();
    assert_eq!(names, CLASSES);
}
