"""Check that the Rust indexer writes the same index as the Python indexer.

    cargo build --release && uv run python scripts/parity.py [vault ...]

Each vault is indexed twice, into two temporary databases, without an embedding model.
Notes, passages, search tokens and links must be equal. Note IDs, passage IDs and index
times are random or ordered differently, so rows are compared by path and line.
"""

import os
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from app.config import Config  # noqa: E402
from app.indexer import Indexer  # noqa: E402
from app.models import Embedder  # noqa: E402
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


def python_index(vault, data):
    config = Config(data_dir=data, generation_url="", generation_model="")
    store = Store(data / "index.sqlite3", config.embedding_dim)
    store.put("vault", str(vault))
    Indexer(store, Embedder(config), config).reconcile()
    store.close()


def rust_index(vault, data):
    env = {**os.environ, "OBSI_DATA_DIR": str(data)}
    subprocess.run([RUST, vault], env=env, check=True, stdout=subprocess.DEVNULL)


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
    return differences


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
