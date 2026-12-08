//! One SQLite publication boundary for text, vectors, provenance and run snapshots.

use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{LazyLock, Once};

use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

use regex::Regex;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params};
use serde_json::{Map, Value, json};

use crate::error::{Result, invalid};

const SCHEMA: &str = "
PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS notes(
 id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL, signature TEXT, identity TEXT,
 hash TEXT, revision INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'pending',
 error TEXT, title TEXT, aliases TEXT NOT NULL DEFAULT '[]', metadata TEXT NOT NULL DEFAULT '{}',
 record_date TEXT, date_source TEXT, indexed_at TEXT, vector_state TEXT DEFAULT 'pending'
);
CREATE TABLE IF NOT EXISTS sections(
 id INTEGER PRIMARY KEY AUTOINCREMENT, note_id TEXT REFERENCES notes(id) ON DELETE CASCADE,
 revision INTEGER NOT NULL, heading TEXT, start INTEGER, end INTEGER, text TEXT, hash TEXT,
 tags TEXT, domains TEXT, embedding_key TEXT
);
CREATE INDEX IF NOT EXISTS section_note ON sections(note_id);
CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(tokens);
CREATE TABLE IF NOT EXISTS embeddings(key TEXT PRIMARY KEY, model TEXT, vector BLOB);
CREATE TABLE IF NOT EXISTS links(
 id INTEGER PRIMARY KEY, section_id INTEGER REFERENCES sections(id) ON DELETE CASCADE,
 raw TEXT, target TEXT, fragment TEXT, kind TEXT, line INTEGER,
 status TEXT, target_note TEXT, target_section INTEGER
);
CREATE TABLE IF NOT EXISTS candidates(
 id INTEGER PRIMARY KEY, section_id INTEGER REFERENCES sections(id) ON DELETE CASCADE,
 revision INTEGER, kind TEXT, topic TEXT, quote TEXT, event_date TEXT, activity_state TEXT,
 relation TEXT DEFAULT 'about', status TEXT DEFAULT 'pending'
);
CREATE TABLE IF NOT EXISTS runs(
 id TEXT PRIMARY KEY, created_at TEXT, question TEXT, payload TEXT NOT NULL
);
";

/// False for frontmatter and for sections that contain headings only.
pub fn searchable_body(text: &str) -> bool {
    static HEADINGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A(?:\s*#{1,6}\s+[^\n]+\n?)+\z").unwrap());
    !(text.starts_with("---\n") || HEADINGS.is_match(text))
}

fn owner_only(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

fn load_vector_extension() {
    static LOAD: Once = Once::new();
    // SAFETY: sqlite3_vec_init is the entry point that SQLite expects for an auto extension.
    LOAD.call_once(|| unsafe {
        rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut rusqlite::ffi::sqlite3,
                *mut *mut std::ffi::c_char,
                *const rusqlite::ffi::sqlite3_api_routines,
            ) -> std::ffi::c_int,
        >(
            sqlite_vec::sqlite3_vec_init as *const ()
        )));
    });
}

/// All rows as JSON objects, so that API responses keep the column names.
pub fn rows(db: &Connection, sql: &str, params: impl Params) -> Result<Vec<Map<String, Value>>> {
    let mut statement = db.prepare(sql)?;
    let names: Vec<String> = statement.column_names().map(|n| n.to_string()).collect();
    let mut found = statement.query(params)?;
    let mut result = Vec::new();
    while let Some(row) = found.next()? {
        let mut item = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(number) => json!(number),
                ValueRef::Real(number) => json!(number),
                ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
                ValueRef::Blob(bytes) => json!(bytes),
            };
            item.insert(name.clone(), value);
        }
        result.push(item);
    }
    Ok(result)
}

/// A text column of a row; an empty string for NULL.
pub fn text<'a>(row: &'a Map<String, Value>, column: &str) -> &'a str {
    row.get(column).and_then(Value::as_str).unwrap_or("")
}

pub fn get(db: &Connection, key: &str) -> Result<Option<Value>> {
    let found = rows(db, "SELECT value FROM settings WHERE key=?", [key])?;
    Ok(found
        .first()
        .and_then(|row| serde_json::from_str(row["value"].as_str()?).ok()))
}

pub fn put(db: &Connection, key: &str, value: Value) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES (?,?)",
        (key, value.to_string()),
    )?;
    Ok(())
}

pub fn remove_sections(db: &Connection, note_id: &str) -> Result<()> {
    for row in rows(db, "SELECT id FROM sections WHERE note_id=?", [note_id])? {
        db.execute("DELETE FROM words WHERE rowid=?", [row["id"].as_i64()])?;
        db.execute("DELETE FROM vectors WHERE rowid=?", [row["id"].as_i64()])?;
    }
    db.execute("DELETE FROM sections WHERE note_id=?", [note_id])?;
    Ok(())
}

/// Run `work` atomically. At the top level this is one transaction; inside a transaction it is
/// a savepoint, so that nested work can roll back alone, as in the Python store.
pub fn atomic<T>(db: &Connection, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nested = !db.is_autocommit();
    let name = format!(
        "nested_{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    db.execute_batch(&if nested {
        format!("SAVEPOINT {name}")
    } else {
        "BEGIN".to_string()
    })?;
    let result = work(db).and_then(|value| {
        db.execute_batch(&if nested {
            format!("RELEASE {name}")
        } else {
            "COMMIT".to_string()
        })?;
        Ok(value)
    });
    if result.is_err() {
        let undo = if nested {
            format!("ROLLBACK TO {name}; RELEASE {name}")
        } else {
            "ROLLBACK".to_string()
        };
        let _ = db.execute_batch(&undo);
    }
    result
}

/// The connection sits behind a reentrant lock, like the Python `RLock`: one thread can hold it
/// across several calls and still call the store's own methods.
pub struct Store {
    db: ReentrantMutex<Connection>,
    dimensions: usize,
    _instance_lock: File,
}

impl Store {
    pub fn open(path: &Path, dimensions: usize) -> Result<Self> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let instance_lock = owner_only(Path::new(&lock_path))?;
        match instance_lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return invalid("Another app instance is already using this index folder.");
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        owner_only(path)?;
        load_vector_extension();
        let db = Connection::open(path)?;
        db.create_scalar_function(
            "searchable_body",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |context| Ok(searchable_body(context.get_raw(0).as_str().unwrap_or(""))),
        )?;
        db.execute_batch(SCHEMA)?;
        let columns = rows(&db, "PRAGMA table_info(notes)", [])?;
        for (name, definition) in [
            ("vector_attempts", "INTEGER NOT NULL DEFAULT 0"),
            ("vector_retry_at", "REAL NOT NULL DEFAULT 0"),
        ] {
            if !columns.iter().any(|column| column["name"] == name) {
                db.execute_batch(&format!("ALTER TABLE notes ADD COLUMN {name} {definition}"))?;
            }
        }
        if get(&db, "vector_dimensions")?.is_some_and(|previous| previous != json!(dimensions)) {
            db.execute_batch(
                "DROP TABLE IF EXISTS vectors; UPDATE notes SET vector_state='pending'",
            )?;
        }
        db.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS vectors USING vec0(\
             embedding float[{dimensions}] distance_metric=cosine)"
        ))?;
        put(&db, "vector_dimensions", json!(dimensions))?;
        put(&db, "schema_version", json!(2))?;
        Ok(Self {
            db: ReentrantMutex::new(db),
            dimensions,
            _instance_lock: instance_lock,
        })
    }

    /// Run `work` on the one connection. Use this for reads and for single statements.
    pub fn with<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        work(&self.db.lock())
    }

    /// Hold the connection across several calls, so that no other thread writes between them.
    pub fn lock(&self) -> ReentrantMutexGuard<'_, Connection> {
        self.db.lock()
    }

    /// Run `work` atomically: commit on success, roll back on an error. Nested calls use savepoints.
    pub fn transaction<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        atomic(&self.db.lock(), work)
    }

    pub fn rows(&self, sql: &str, params: impl Params) -> Result<Vec<Map<String, Value>>> {
        self.with(|db| rows(db, sql, params))
    }

    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        self.with(|db| get(db, key))
    }

    pub fn put(&self, key: &str, value: Value) -> Result<()> {
        self.with(|db| put(db, key, value))
    }

    pub fn compact(&self) -> Result<()> {
        self.with(|db| {
            Ok(db.execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE)",
            )?)
        })
    }

    /// Delete the local index and history. The job tables exist only after the first job.
    pub fn erase(&self) -> Result<()> {
        self.transaction(|db| {
            for table in [
                "query_events",
                "query_jobs",
                "candidates",
                "links",
                "words",
                "vectors",
                "sections",
                "notes",
                "embeddings",
                "runs",
                "settings",
            ] {
                let exists =
                    !rows(db, "SELECT 1 FROM sqlite_master WHERE name=?", [table])?.is_empty();
                if exists {
                    db.execute_batch(&format!("DELETE FROM {table}"))?;
                }
            }
            Ok(())
        })?;
        self.compact()?;
        self.put("vector_dimensions", json!(self.dimensions))?;
        self.put("schema_version", json!(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dimensions: usize) -> (tempfile::TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&folder.path().join("index.sqlite3"), dimensions).unwrap();
        (folder, store)
    }

    #[test]
    fn settings_keep_json_values() {
        let (_folder, store) = store(384);
        store.put("excludes", json!(["Private", "업무"])).unwrap();
        assert_eq!(
            store.get("excludes").unwrap(),
            Some(json!(["Private", "업무"]))
        );
        assert_eq!(store.get("missing").unwrap(), None);
        assert_eq!(store.get("vector_dimensions").unwrap(), Some(json!(384)));
    }

    #[test]
    fn files_are_owner_only_and_one_instance_holds_the_lock() {
        let (folder, _store) = store(384);
        let path = folder.path().join("index.sqlite3");
        for name in ["index.sqlite3", "index.sqlite3.lock"] {
            let mode = folder
                .path()
                .join(name)
                .metadata()
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        let second = Store::open(&path, 384).err().unwrap();
        assert!(second.to_string().contains("Another app instance"));
    }

    #[test]
    fn text_and_vector_search_work_and_a_failed_transaction_rolls_back() {
        let (_folder, store) = store(4);
        let vector: Vec<u8> = [1f32, 0.0, 0.0, 0.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        store
            .transaction(|db| {
                db.execute("INSERT INTO notes(id,path) VALUES('n1','a.md')", [])?;
                db.execute(
                    "INSERT INTO sections(id,note_id,revision,text) VALUES(1,'n1',1,'# 제목\n')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO words(rowid,tokens) VALUES(1,'프로젝트 검토')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO vectors(rowid,embedding) VALUES(1,?)",
                    [&vector],
                )?;
                Ok(())
            })
            .unwrap();
        let text = store
            .rows("SELECT rowid FROM words WHERE words MATCH '검토'", [])
            .unwrap();
        assert_eq!(text[0]["rowid"], 1);
        let near = store
            .rows(
                "SELECT rowid FROM vectors WHERE embedding MATCH ? AND k=1",
                [&vector],
            )
            .unwrap();
        assert_eq!(near[0]["rowid"], 1);
        let body = store
            .rows("SELECT searchable_body(text) body FROM sections", [])
            .unwrap();
        assert_eq!(body[0]["body"], 0);

        let failed = store.transaction(|db| {
            remove_sections(db, "n1")?;
            invalid::<()>("stop")
        });
        assert!(failed.is_err());
        assert_eq!(store.rows("SELECT id FROM sections", []).unwrap().len(), 1);
    }

    #[test]
    fn a_new_vector_size_rebuilds_the_vector_table() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.sqlite3");
        let first = Store::open(&path, 4).unwrap();
        first
            .with(|db| {
                Ok(db.execute(
                    "INSERT INTO notes(id,path,vector_state) VALUES('n','a.md','k')",
                    [],
                )?)
            })
            .unwrap();
        drop(first);
        let second = Store::open(&path, 8).unwrap();
        let notes = second.rows("SELECT vector_state FROM notes", []).unwrap();
        assert_eq!(notes[0]["vector_state"], "pending");
        second.erase().unwrap();
        assert!(second.rows("SELECT id FROM notes", []).unwrap().is_empty());
        assert_eq!(second.get("vector_dimensions").unwrap(), Some(json!(8)));
    }

    #[test]
    fn heading_only_and_frontmatter_sections_are_not_searchable() {
        assert!(!searchable_body("---\ndate: 2026-09-01\n---\n"));
        assert!(!searchable_body("# 기록\n\n## 업무\n"));
        assert!(searchable_body("## 업무\n프로젝트 진행 검토 기록.\n"));
    }

    #[test]
    fn nested_transactions_roll_back_alone_and_the_lock_is_reentrant() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&folder.path().join("index.sqlite3"), 4).unwrap();
        let _held = store.lock();
        store
            .transaction(|db| {
                put(db, "outer", json!(1))?;
                let inner = store.transaction(|db| {
                    put(db, "inner", json!(2))?;
                    invalid::<()>("stop")
                });
                assert!(inner.is_err());
                Ok(())
            })
            .unwrap();
        assert_eq!(store.get("outer").unwrap(), Some(json!(1)));
        assert_eq!(store.get("inner").unwrap(), None);
    }
}
