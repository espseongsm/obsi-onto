//! Passage vectors: reuse stored vectors, embed only new inputs, and retry after a failure.

use super::*;

pub(super) fn retry_state(db: &Connection, note_id: &str, failed: bool) -> Result<()> {
    let attempts: i64 = db.query_row(
        "SELECT vector_attempts FROM notes WHERE id=?",
        [note_id],
        |row| row.get(0),
    )?;
    let (attempts, retry_at) = if failed {
        let wait = (30.0 * 2f64.powi(attempts.min(6) as i32)).min(1800.0);
        ((attempts + 1).min(10), unix_seconds() + wait)
    } else {
        (0, 0.0)
    };
    db.execute(
        "UPDATE notes SET vector_attempts=?,vector_retry_at=? WHERE id=?",
        (attempts, retry_at, note_id),
    )?;
    Ok(())
}

impl Indexer {
    /// Store new vectors for a note whose text did not change; passage IDs stay the same.
    pub(super) fn retry_vectors(
        &mut self,
        root: &Path,
        path: &str,
        note_id: &str,
        old: &Row,
        source: &str,
    ) -> Result<()> {
        let mut parsed = parse_markdown(source, path, &self.daily_pattern()?)?;
        let vectors = match self.vectors(&mut parsed) {
            Ok(vectors) => vectors,
            Err(Error::Db(error)) => return Err(Error::Db(error)),
            Err(_) => {
                return self.store.transaction(|db| {
                    db.execute(
                        "UPDATE notes SET vector_state='pending',error=? WHERE id=?",
                        ("Semantic indexing pending: the model call failed.", note_id),
                    )?;
                    retry_state(db, note_id, true)
                });
            }
        };
        let (latest, _) = read_stable(root, path)?;
        self.count("body_reads", 1);
        if digest(&latest) != text(old, "hash") {
            return invalid("The source text changed during the vector update.");
        }
        let key = self.embedder.key();
        self.store.transaction(|db| {
            let stored = rows(
                db,
                "SELECT id,hash FROM sections WHERE note_id=? ORDER BY start",
                [note_id],
            )?;
            let same = stored.len() == parsed.sections.len()
                && stored
                    .iter()
                    .zip(&parsed.sections)
                    .all(|(s, new)| text(s, "hash") == new.hash);
            if !same {
                return invalid("The passage structure changed. Run a deep scan.");
            }
            for (stored, section) in stored.iter().zip(&parsed.sections) {
                let id = stored["id"].as_i64();
                let vector = section
                    .embedding_key
                    .as_ref()
                    .and_then(|key| vectors.get(key));
                db.execute("DELETE FROM vectors WHERE rowid=?", [id])?;
                db.execute(
                    "INSERT INTO vectors(rowid,embedding) VALUES(?,?)",
                    (id, vector),
                )?;
                db.execute(
                    "UPDATE sections SET embedding_key=? WHERE id=?",
                    (&section.embedding_key, id),
                )?;
            }
            db.execute(
                "UPDATE notes SET vector_state=?,error=NULL WHERE id=?",
                (&key, note_id),
            )?;
            retry_state(db, note_id, false)
        })
    }

    /// A vector for each passage: reuse stored vectors and embed only the new inputs.
    pub(super) fn vectors(&mut self, parsed: &mut Parsed) -> Result<HashMap<String, Vec<u8>>> {
        let model = self.embedder.key();
        let (mut result, mut missing) = (HashMap::new(), Vec::new());
        self.store.with(|db| {
            for section in &mut parsed.sections {
                let input = format!("{}\n{}\n{}", parsed.title, section.heading, section.text);
                let key = digest(&format!("{model}\n{input}"));
                section.embedding_key = Some(key.clone());
                let mut cached = db.prepare("SELECT vector FROM embeddings WHERE key=?")?;
                let mut found = cached.query([&key])?;
                match found.next()? {
                    Some(row) => {
                        result.insert(key, row.get::<_, Vec<u8>>(0)?);
                    }
                    None if !missing.iter().any(|(known, _)| *known == key) => {
                        missing.push((key, input));
                    }
                    None => {}
                }
            }
            Ok(())
        })?;
        if missing.is_empty() {
            return Ok(result);
        }
        let inputs: Vec<String> = missing.iter().map(|(_, input)| input.clone()).collect();
        let embedded = self.embedder.embed(&inputs)?;
        self.count("embedding_calls", inputs.len() as u64);
        if embedded.len() != missing.len() {
            return invalid("Invalid embedding dimensions or values.");
        }
        self.store.transaction(|db| {
            for ((key, _), vector) in missing.into_iter().zip(embedded) {
                db.execute(
                    "INSERT OR REPLACE INTO embeddings VALUES(?,?,?)",
                    (&key, &model, &vector),
                )?;
                result.insert(key, vector);
            }
            Ok(result)
        })
    }
}
