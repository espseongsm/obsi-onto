"""Check that the Rust indexer writes the same index as the Python indexer.

    cargo build --release && uv run python scripts/parity.py [vault ...]

Each vault is indexed twice, into two temporary databases, without an embedding model.
Notes, passages, search tokens and links must be equal. Note IDs, passage IDs and index
times are random or ordered differently, so rows are compared by path and line.

Then both implementations project the RDF graph of the Python database, after the script adds
reviewed and unreviewed candidates. The triples, the check result and the graph neighbors of
every active passage must be equal. Last, both answer the same questions on that database:
the plan, the verified evidence rows in order, the graph paths and the warnings must be equal.
"""

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from rdflib import Literal  # noqa: E402

from app.config import Config  # noqa: E402
from app.indexer import Indexer  # noqa: E402
from app.models import Embedder  # noqa: E402
from app.ontology import Ontology  # noqa: E402
from app.search import Search, plan  # noqa: E402
from app.storage import Store  # noqa: E402

RUST = ROOT / "target/release/obsi-onto"
NOTES = (
    "SELECT path,identity,signature,hash,revision,state,title,aliases,metadata,record_date,"
    "date_source,vector_state,error IS NOT NULL failed FROM notes"
)
SECTIONS = (
    "SELECT n.path,s.start,s.end,s.revision,s.heading,s.text,s.hash,s.tags,s.domains,w.tokens "
    "FROM sections s JOIN notes n ON n.id=s.note_id JOIN words w ON w.rowid=s.id"
)
LINKS = (
    "SELECT n.path,s.start,l.line,l.raw,l.kind,l.target,l.fragment,l.status,"
    "tn.path target_path,ts.start target_start FROM links l "
    "JOIN sections s ON s.id=l.section_id JOIN notes n ON n.id=s.note_id "
    "LEFT JOIN notes tn ON tn.id=l.target_note LEFT JOIN sections ts ON ts.id=l.target_section"
)

ACTIVE = (
    "SELECT s.id FROM sections s JOIN notes n ON n.id=s.note_id "
    "WHERE n.state='ready' AND n.revision=s.revision ORDER BY s.id"
)
# kind, topic, quote, event_date, activity_state, status
REVIEWS = (
    ("Claim", "A기업", "검토한 판단", "2026-09-20", None, "accepted"),
    ("Activity", "프로젝트 B", "진행한 일", None, "done", "accepted"),
    ("Activity", "셀프서비스", "", "", "planned", "accepted"),
    ("Claim", "a/b c~", "인용", None, None, "accepted"),
    ("Claim", "검토 전", "보류", None, None, "pending"),
    ("Claim", "거절", "거절됨", None, None, "rejected"),
)

# question, domain, start, end; each is asked in each mode.
QUESTIONS = (
    ("계약 검토", "all", None, None),
    ("A기업 매수 검토", "all", None, None),
    ("A기업과 B기업을 비교해줘", "investment", None, None),
    ("프로젝트 진행 검토 기록", "work", "2026-09-01", "2026-09-30"),
    ("고객 포털 셀프서비스", "all", None, None),
    ("What did I record about the portal?", "all", None, None),
    ("지난주 업무를 요약해줘", "all", None, None),
    ("담당자 일정 요구사항", "all", "2026-09-01", None),
)
MODES = ("lexical", "semantic", "hybrid")


def python_index(vault, data):
    config = Config(data_dir=data, generation_url="", generation_model="")
    store = Store(data / "index.sqlite3", config.embedding_dim)
    store.put("vault", str(vault))
    Indexer(store, Embedder(config), config).reconcile()
    store.close()


def rust_index(vault, data):
    env = {**os.environ, "OBSI_DATA_DIR": str(data)}
    subprocess.run([RUST, vault], env=env, check=True, stdout=subprocess.DEVNULL)


def add_reviews(store):
    sections = [row["id"] for row in store.rows(ACTIVE)]
    if not sections:
        return
    with store.transaction() as db:
        for index, review in enumerate(REVIEWS):
            db.execute(
                "INSERT INTO candidates(section_id,revision,kind,topic,quote,event_date,"
                "activity_state,status) VALUES(?,1,?,?,?,?,?,?)",
                (sections[index * 7 % len(sections)], *review),
            )
        store.put("generation", store.get("generation", 0) + 1)


def term(value):
    if isinstance(value, Literal):
        return {"literal": str(value), "datatype": str(value.datatype) if value.datatype else None}
    return str(value)


def python_graph(data):
    config = Config(data_dir=data, generation_url="", generation_model="")
    store = Store(data / "index.sqlite3", config.embedding_dim)
    add_reviews(store)
    ontology = Ontology(store)
    ontology.refresh()
    sections = [row["id"] for row in store.rows(ACTIVE)]
    result = {
        "generation": ontology.version,
        "validation": ontology.validation,
        "triples": [[term(value) for value in triple] for triple in ontology.graph],
        "neighbors": ontology.neighbors(sections),
    }
    store.close()
    return result


def rust_graph(data):
    env = {**os.environ, "OBSI_DATA_DIR": str(data)}
    run = subprocess.run([RUST, "--graph"], env=env, check=True, capture_output=True, text=True)
    return json.loads(run.stdout)


def compare_graph(data):
    python, rust = python_graph(data), rust_graph(data)
    differences = 0
    for key in ("generation", "validation", "neighbors"):
        if python[key] != rust[key]:
            differences += 1
            print(f"  graph {key}")
            print(f"    python: {str(python[key])[:500]}")
            print(f"    rust:   {str(rust[key])[:500]}")
    triples = [
        {json.dumps(triple, ensure_ascii=False, sort_keys=True) for triple in side["triples"]}
        for side in (python, rust)
    ]
    for name, extra in (("python", triples[0] - triples[1]), ("rust", triples[1] - triples[0])):
        differences += len(extra)
        for line in sorted(extra)[:10]:
            print(f"    only {name}: {line}")
    print(
        f"  graph: {len(triples[0])} python triples, {len(triples[1])} rust, "
        f"{len(python['neighbors'])} neighbors"
    )
    return differences


def python_search(data):
    config = Config(data_dir=data, generation_url="", generation_model="")
    store = Store(data / "index.sqlite3", config.embedding_dim)
    embedder = Embedder(config)
    indexer = Indexer(store, embedder, config)
    search = Search(store, embedder, Ontology(store), None, indexer)
    results = []
    for question, domain, start, end in QUESTIONS:
        for mode in MODES:
            spec = plan(question, domain, start, end)
            evidence, paths, warnings, count = search.retrieve(question, spec, mode)
            verified, unavailable = search.verify(search.supplement(evidence, spec))
            results.append(
                {
                    "plan": spec,
                    "evidence": verified,
                    "paths": paths,
                    "warnings": warnings,
                    "count": count,
                    "unavailable": unavailable,
                }
            )
    store.close()
    return results


def rust_search(data):
    env = {**os.environ, "OBSI_DATA_DIR": str(data)}
    lines = "".join(
        json.dumps({"question": q, "domain": d, "start": s, "end": e, "mode": m}) + "\n"
        for q, d, s, e in QUESTIONS
        for m in MODES
    )
    run = subprocess.run(
        [RUST, "--retrieve"], env=env, input=lines, check=True, capture_output=True, text=True
    )
    return [json.loads(line) for line in run.stdout.splitlines()]


def compare_search(data):
    python, rust = python_search(data), rust_search(data)
    differences, found = 0, 0
    asked = [(q, m) for q, *_ in QUESTIONS for m in MODES]
    for (question, mode), left, right in zip(asked, python, rust, strict=True):
        found += len(left["evidence"])
        if left != right:
            differences += 1
            print(f"  search {question!r} {mode}")
            for key in left:
                if left[key] != right.get(key):
                    print(f"    {key} python: {str(left[key])[:400]}")
                    print(f"    {key} rust:   {str(right.get(key))[:400]}")
    print(f"  search: {len(asked)} questions, {found} evidence rows")
    return differences


def dump(data):
    db = sqlite3.connect(data / "index.sqlite3")
    result = {}
    for name, sql, size in (("notes", NOTES, 1), ("sections", SECTIONS, 2), ("links", LINKS, 5)):
        rows = {}
        for row in db.execute(sql):
            rows.setdefault(row[:size], []).append(row[size:])
        result[name] = {key: sorted(values, key=repr) for key, values in rows.items()}
    db.close()
    return result


def compare(vault):
    vault = Path(vault).resolve()
    with tempfile.TemporaryDirectory(prefix="obsi-parity-") as temp:
        base = Path(temp).resolve()
        dumps = []
        for name, index in (("python", python_index), ("rust", rust_index)):
            (base / name).mkdir()
            index(vault, base / name)
            dumps.append(dump(base / name))
        graph_differences = compare_graph(base / "python")
        graph_differences += compare_search(base / "python")
    differences = 0
    for table in ("notes", "sections", "links"):
        python, rust = dumps[0][table], dumps[1][table]
        for key in sorted(set(python) | set(rust), key=repr):
            if python.get(key) != rust.get(key):
                differences += 1
                if differences <= 10:
                    print(f"  {table} {key}")
                    print(f"    python: {python.get(key)}")
                    print(f"    rust:   {rust.get(key)}")
        print(f"  {table}: {len(python)} python, {len(rust)} rust")
    return differences + graph_differences


def main():
    if not RUST.exists():
        raise SystemExit("Build the Rust binary first: cargo build --release")
    vaults = sys.argv[1:] or [ROOT / "examples/vault", ROOT / "tests/parity-vault"]
    total = 0
    for vault in vaults:
        print(vault)
        total += compare(vault)
    print(f"{total} differences")
    raise SystemExit(1 if total else 0)


if __name__ == "__main__":
    main()
