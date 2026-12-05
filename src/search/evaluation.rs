//! Retrieval evaluation on the five fictional notes of `examples/vault`, with the real local
//! model and no generation. It needs the prepared model, so it runs only on request and writes
//! `docs/evaluation.json`:
//! `OBSI_TEST_DATA_DIR=<data dir with models/> cargo test --release evaluation -- --ignored`.

use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde_json::{Map, json};

use super::{QueryVector, Search, plan};
use crate::config::{Config, LOCAL_MODEL, ROOT};
use crate::embedding;
use crate::indexer::Indexer;
use crate::ontology::Ontology;
use crate::storage::Store;
use crate::testing::config;

/// A question, the note of its expected passage, and a phrase of that passage.
const CASES: [(&str, &str, &str); 20] = [
    (
        "고객이 결제 상태를 찾기 어렵다고 말한 기록",
        "2026-09-21.md",
        "고객이 결제 상태",
    ),
    (
        "프로젝트 B에서 대시보드를 뒤로 미룬 결정",
        "2026-09-24.md",
        "개발을 뒤로 미뤘다",
    ),
    (
        "계약 상태 화면 초안을 작성한 기록",
        "2026-09-24.md",
        "초안을 작성했고",
    ),
    (
        "결제 화면을 만들 예정이라고 한 계획",
        "2026-09-21.md",
        "작성할 예정이다",
    ),
    (
        "내가 A기업을 긍정적으로 본 이유",
        "2026-09-21.md",
        "영업현금흐름이 개선",
    ),
    (
        "A기업 매수 판단을 보류한 이유",
        "2026-09-24.md",
        "매수 판단을 보류",
    ),
    (
        "주식 두 주를 판 가상 거래 기록",
        "2026-09-24.md",
        "2주를 주당 100원",
    ),
    (
        "매수 전에 확인해야 하는 투자 원칙",
        "투자 원칙.md",
        "부채 상환 능력",
    ),
    (
        "좋은 이야기만으로 수익성을 가정하지 않는다는 원칙",
        "투자 원칙.md",
        "좋은 이야기만으로",
    ),
    (
        "판단이 바뀌면 무엇을 기록하나",
        "투자 원칙.md",
        "바뀐 이유와 확인할 자료",
    ),
    (
        "다음 논의를 짧게 하기 위한 내 생각",
        "2026-09-21.md",
        "다음 논의가 짧아질",
    ),
    (
        "담당자 없이 해결한 문의 비율",
        "프로젝트 B.md",
        "해결한 문의 비율",
    ),
    (
        "고객 포털이라는 프로젝트의 목적",
        "프로젝트 B.md",
        "셀프서비스 포털",
    ),
    (
        "에이기업의 분석 기록은 어디에 연결되나",
        "A기업.md",
        "가정을 재검토했다",
    ),
    (
        "매수 검토가 실제 거래는 아니었던 기록",
        "2026-09-21.md",
        "실제 거래하지 않았다",
    ),
    (
        "고객 인터뷰를 근거로 계약 조회를 먼저 제공",
        "2026-09-24.md",
        "고객 인터뷰가 근거",
    ),
    (
        "매출이 돈으로 들어오는지 확인하지 못한 판단",
        "2026-09-24.md",
        "현금 유입으로 이어지는지",
    ),
    (
        "만든 화면을 동료에게 검토 요청한 기록",
        "2026-09-24.md",
        "동료 검토를 요청",
    ),
    (
        "결정 이유를 문서로 남기려는 생각",
        "2026-09-21.md",
        "문서에 결정 이유",
    ),
    (
        "확인되지 않은 실적을 당시 가정이라고 표시한 기록",
        "2026-09-21.md",
        "검증된 실적이 아니다",
    ),
];

#[test]
#[ignore = "needs the prepared local model"]
fn retrieval_evaluation() {
    let data = std::env::var("OBSI_TEST_DATA_DIR").expect("OBSI_TEST_DATA_DIR");
    let embedder = embedding::create(&Config {
        embedding_dim: 384,
        ..config(data.into(), None)
    })
    .unwrap();
    assert!(
        embedder.ready(),
        "Prepare the local model first; OBSI_TEST_DATA_DIR must hold its models/ folder."
    );
    let folder = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&folder.path().join("index.sqlite3"), 384).unwrap());
    store
        .put("vault", json!(format!("{ROOT}/examples/vault")))
        .unwrap();
    let mut indexer = Indexer::new(store.clone(), embedder.clone());
    let started = Instant::now();
    indexer.reconcile(None, false).unwrap();
    let mut ontology = Ontology::new();
    ontology.refresh(&store).unwrap();
    let mut initial = indexer.metrics.clone();
    initial.insert(
        "total_seconds".into(),
        json!(started.elapsed().as_secs_f64()),
    );
    indexer.reconcile(None, false).unwrap();
    let unchanged = indexer.metrics.clone();
    let search = Search {
        store,
        embedder: embedder.clone(),
        ontology: Arc::new(Mutex::new(ontology)),
    };
    let (mut metrics, mut cases) = (Map::new(), Vec::new());
    let count = CASES.len() as f64;
    for mode in ["lexical", "semantic", "hybrid"] {
        let (mut hit, mut rr, mut precision, mut valid, mut total, mut elapsed) =
            (0.0, 0.0, 0.0, 0, 0, 0.0);
        for (question, path, needle) in CASES {
            let started = Instant::now();
            let spec = plan(question, "all", None, None);
            let found = search
                .retrieve(question, &spec, mode, 5, QueryVector::Compute)
                .unwrap();
            elapsed += started.elapsed().as_secs_f64();
            let ranks: Vec<usize> = found
                .evidence
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    row["path"] == path && row["text"].as_str().unwrap_or("").contains(needle)
                })
                .map(|(index, _)| index + 1)
                .collect();
            let first = ranks.iter().min().copied();
            hit += f64::from(u8::from(first.is_some()));
            rr += first.map_or(0.0, |rank| 1.0 / rank as f64);
            precision += ranks.len() as f64 / found.evidence.len().max(1) as f64;
            total += found.evidence.len();
            valid += search.verify(found.evidence).unwrap().0.len();
            cases.push(json!({
                "mode": mode,
                "question": question,
                "rank": first,
                "expected_path": path,
                "warnings": found.warnings,
            }));
        }
        metrics.insert(
            mode.into(),
            json!({
                "hit_at_5": hit / count,
                "mrr_at_5": rr / count,
                "strict_precision_at_5": precision / count,
                "source_verification": valid as f64 / total.max(1) as f64,
                "mean_seconds": elapsed / count,
            }),
        );
    }
    let report = json!({
        "model": LOCAL_MODEL,
        "model_fingerprint": embedder.key(),
        "fixture_notes": 5,
        "questions": CASES.len(),
        "metrics": metrics,
        "initial_index": initial,
        "unchanged_scan": unchanged,
        "cases": cases,
    });
    let output = format!("{ROOT}/docs/evaluation.json");
    std::fs::write(output, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    let summary = json!({"metrics": report["metrics"], "unchanged_scan": unchanged});
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
}
