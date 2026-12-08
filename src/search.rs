//! Bounded hybrid retrieval, live source verification and evidence rows.
//! Python reference: `app/search.py`.

#[cfg(test)]
mod evaluation;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use chrono::{Datelike, Duration, Local, NaiveDate};
use parking_lot::Mutex;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use rusqlite::params_from_iter;
use serde_json::{Map, Value, json};

use crate::embedding::Embedder;
use crate::error::{Error, Result, invalid};
use crate::files::{excluded, read_stable};
use crate::indexer::{invalidate, vault_root};
use crate::markdown::{WORDS, digest, search_tokens, split_lines};
use crate::ontology::Ontology;
use crate::storage::{Store, text};

pub type Row = Map<String, Value>;

const STOP: [&str; 32] = [
    "내",
    "내가",
    "나는",
    "어떤",
    "어떻게",
    "무엇",
    "무엇이었나",
    "왜",
    "좀",
    "알려줘",
    "정리",
    "요약",
    "해줘",
    "기록",
    "기록한",
    "대한",
    "관한",
    "이번",
    "지난주",
    "이번주",
    "주",
    "한",
    "것",
    "있나",
    "있어",
    "최근",
    "그리고",
    "관해",
    "했나",
    "last",
    "this",
    "week",
];

/// Python `urllib.parse.quote(text, safe="")`.
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~');

/// An Obsidian link that opens `path`, encoded as Python `urlencode(..., quote_via=quote)`.
pub fn obsidian_uri(path: &str) -> String {
    format!("obsidian://open?path={}", utf8_percent_encode(path, QUOTE))
}

fn insensitive(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).unwrap()
}

// Korean words match inside longer words because particles attach to them.
// English words must start a word, so "investigate" is not "investment".
static INTENTS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        ("compare", r"비교|달라|\bcompar|\bdiffer"),
        ("connections", r"연결|\bconnect"),
        ("count", r"몇|\bhow many\b"),
        ("summarize", r"요약|\bsummar"),
    ]
    .into_iter()
    .map(|(name, pattern)| (name, insensitive(pattern)))
    .collect()
});

static PERIODS: LazyLock<[Regex; 5]> = LazyLock::new(|| {
    [
        r"지난 ?주|\blast week\b",
        r"이번 ?주|\bthis week\b",
        r"이번 ?달|\bthis month\b",
        r"오늘|\btoday\b",
        r"어제|\byesterday\b",
    ]
    .map(insensitive)
});

static INVESTMENT: LazyLock<Regex> =
    LazyLock::new(|| insensitive(r"투자|\binvest(?:s|ed|ing|ments?)?\b"));

static PARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(에서는|으로|에서|에게|대한|관한|에는|을|를|은|는|이|가|에|의)$").unwrap()
});

/// The search plan of a question. `today` is the local date, as Python `date.today()`.
pub fn plan_on(
    question: &str,
    domain: &str,
    start: Option<&str>,
    end: Option<&str>,
    today: NaiveDate,
) -> Value {
    let intent = INTENTS
        .iter()
        .find(|(_, pattern)| pattern.is_match(question))
        .map_or("find", |(name, _)| name);
    let given = |value: Option<&str>| value.filter(|value| !value.is_empty()).map(str::to_string);
    let (mut start, mut end) = (given(start), given(end));
    if start.is_none() && end.is_none() {
        let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
        let period = match PERIODS
            .iter()
            .position(|pattern| pattern.is_match(question))
        {
            Some(0) => Some((monday - Duration::days(7), monday - Duration::days(1))),
            Some(1) => Some((monday, today)),
            Some(2) => Some((today.with_day(1).unwrap_or(today), today)),
            Some(3) => Some((today, today)),
            Some(4) => Some((today - Duration::days(1), today - Duration::days(1))),
            _ => None,
        };
        if let Some((first, last)) = period {
            (start, end) = (Some(first.to_string()), Some(last.to_string()));
        }
    }
    let mut domain = domain.to_string();
    if domain == "all" {
        // English "work" is left out: "How does it work?" is not about work notes.
        if question.contains("업무") {
            domain = "work".to_string();
        } else if INVESTMENT.is_match(question) {
            domain = "investment".to_string();
        }
    }
    json!({
        "intent": intent,
        "domain": domain,
        "start": start,
        "end": end,
        "date_basis": "기록일",
        "max_graph_hops": 2,
    })
}

pub fn plan(question: &str, domain: &str, start: Option<&str>, end: Option<&str>) -> Value {
    plan_on(question, domain, start, end, Local::now().date_naive())
}

/// An FTS5 query of the question's words: particles removed, stop words left out.
pub fn fts_query(question: &str) -> String {
    let lower = question.to_lowercase();
    let mut selected: Vec<String> = Vec::new();
    for found in WORDS.find_iter(&lower) {
        let word = PARTICLE.replace(found.as_str(), "");
        if word.chars().count() >= 2 && !STOP.contains(&word.as_ref()) {
            selected.extend(search_tokens(&word).split_whitespace().map(str::to_string));
        }
    }
    let mut seen = HashSet::new();
    selected
        .into_iter()
        .filter(|token| seen.insert(token.clone()))
        .map(|token| format!("\"{token}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// How a retrieval gets its question vector.
pub enum QueryVector {
    /// Embed the question now; tests use it.
    #[cfg(test)]
    Compute,
    /// Use a vector made earlier; `None` means that no vector could be made.
    Given(Option<Vec<u8>>),
}

pub struct Retrieved {
    pub evidence: Vec<Row>,
    pub paths: Vec<Value>,
    pub warnings: Vec<String>,
    pub count: usize,
}

/// The Python exception name that the same failure has, for warnings that name it.
pub fn python_name(error: &Error) -> &'static str {
    match error {
        Error::Invalid(_) | Error::Unprocessable(_) => "ValueError",
        Error::Missing => "KeyError",
        Error::Db(_) => "OperationalError",
        Error::Io(_) => "OSError",
    }
}

/// Scores in first-seen order, so that a stable sort keeps Python's order for ties.
#[derive(Default)]
struct Scores {
    order: Vec<i64>,
    score: HashMap<i64, f64>,
    routes: HashMap<i64, Vec<String>>,
}

impl Scores {
    fn rank(&mut self, eligible: &HashSet<i64>, ids: &[i64], route: &str, weight: f64) {
        for (position, sid) in ids.iter().enumerate() {
            if !eligible.contains(sid) {
                continue;
            }
            let score = self.score.entry(*sid).or_insert_with(|| {
                self.order.push(*sid);
                0.0
            });
            *score += weight / (60.0 + (position + 1) as f64);
            self.routes.entry(*sid).or_default().push(route.to_string());
        }
    }

    fn best(&self, limit: usize) -> Vec<i64> {
        let mut ordered = self.order.clone();
        ordered.sort_by(|a, b| self.score[b].total_cmp(&self.score[a]));
        ordered.truncate(limit);
        ordered
    }
}

fn ids_json(ids: impl IntoIterator<Item = i64>) -> String {
    serde_json::to_string(&ids.into_iter().collect::<Vec<_>>()).unwrap_or_default()
}

pub struct Search {
    pub store: Arc<Store>,
    pub embedder: Arc<dyn Embedder>,
    pub ontology: Arc<Mutex<Ontology>>,
}

impl Search {
    /// The SQL conditions of a plan's scope and their values.
    fn scope(spec: &Value) -> (String, Vec<String>) {
        let mut clauses = vec![
            "n.state='ready'".to_string(),
            "n.revision=s.revision".to_string(),
            "searchable_body(s.text)".to_string(),
        ];
        let mut params = Vec::new();
        let domain = spec["domain"].as_str().unwrap_or("all");
        if domain != "all" {
            clauses.push("EXISTS(SELECT 1 FROM json_each(s.domains) WHERE value=?)".to_string());
            params.push(domain.to_string());
        }
        for (key, op) in [("start", ">="), ("end", "<=")] {
            if let Some(value) = spec[key].as_str().filter(|value| !value.is_empty()) {
                clauses.push(format!("n.record_date {op} ?"));
                params.push(value.to_string());
            }
        }
        (clauses.join(" AND "), params)
    }

    /// Passages in the plan's scope, in SQL order; only the given IDs when there are some.
    pub fn eligible(
        &self,
        spec: &Value,
        ids: Option<&[i64]>,
        metadata_only: bool,
    ) -> Result<Vec<Row>> {
        let (scope, mut params) = Self::scope(spec);
        let columns = if metadata_only {
            "s.id,n.record_date"
        } else {
            "s.*,n.path,n.title,n.hash note_hash,n.record_date,n.date_source,n.aliases"
        };
        let mut sql = format!(
            "SELECT {columns} FROM sections s JOIN notes n ON n.id=s.note_id WHERE {scope}"
        );
        if let Some(ids) = ids {
            sql += " AND s.id IN (SELECT value FROM json_each(?))";
            params.push(ids_json(ids.iter().copied()));
        }
        self.store.rows(&sql, params_from_iter(params.iter()))
    }

    /// The question's vector, or a warning when the model failed. Lexical search needs none.
    pub fn query_vector(&self, question: &str, mode: &str) -> (Option<Vec<u8>>, Option<String>) {
        if mode == "lexical" || !self.embedder.ready() {
            return (None, None);
        }
        match self.embedder.embed(&[question.to_string()]) {
            Ok(mut vectors) if !vectors.is_empty() => (Some(vectors.remove(0)), None),
            _ => (
                None,
                Some("Semantic search failed. Keyword search was used instead.".to_string()),
            ),
        }
    }

    /// An evidence row: the passage, its citation, its retrieval routes and an Obsidian link.
    pub fn source(&self, row: &Row, routes: &[String]) -> Result<Row> {
        let root = vault_root(&self.store)?.unwrap_or_default();
        let heading = text(row, "heading");
        let mut path = root.join(text(row, "path")).to_string_lossy().into_owned();
        if !heading.is_empty() {
            path = format!("{path}#{heading}");
        }
        let mut item = row.clone();
        item.insert("citation".into(), json!(format!("S{}", row["id"])));
        item.insert("routes".into(), json!(routes));
        item.insert("uri".into(), json!(obsidian_uri(&path)));
        Ok(item)
    }

    /// Add up to 12 other passages in scope from the same notes, as context.
    pub fn supplement(&self, evidence: Vec<Row>, spec: &Value) -> Result<Vec<Row>> {
        if evidence.is_empty() {
            return Ok(evidence);
        }
        let (scope, mut params) = Self::scope(spec);
        let mut notes: Vec<&str> = Vec::new();
        for item in &evidence {
            let note = text(item, "note_id");
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        params.push(serde_json::to_string(&notes).unwrap_or_default());
        params.push(ids_json(
            evidence.iter().filter_map(|item| item["id"].as_i64()),
        ));
        let rows = self.store.rows(
            &format!(
                "SELECT s.id FROM sections s JOIN notes n ON n.id=s.note_id WHERE {scope} \
                 AND s.note_id IN (SELECT value FROM json_each(?)) \
                 AND s.id NOT IN (SELECT value FROM json_each(?)) ORDER BY n.path,s.start LIMIT 12"
            ),
            params_from_iter(params.iter()),
        )?;
        let ids: Vec<i64> = rows.iter().filter_map(|row| row["id"].as_i64()).collect();
        let additional: HashMap<i64, Row> = self
            .eligible(spec, Some(&ids), false)?
            .into_iter()
            .filter_map(|row| Some((row["id"].as_i64()?, row)))
            .collect();
        let mut result = evidence;
        for id in ids {
            if let Some(row) = additional.get(&id) {
                result.push(self.source(row, &["같은 노트 맥락".to_string()])?);
            }
        }
        Ok(result)
    }

    /// Rank passages by words, meaning and graph relations with reciprocal rank fusion.
    pub fn retrieve(
        &self,
        question: &str,
        spec: &Value,
        mode: &str,
        limit: usize,
        query_vector: QueryVector,
    ) -> Result<Retrieved> {
        let eligible = self.eligible(spec, None, true)?;
        let dates: HashMap<i64, Value> = eligible
            .iter()
            .filter_map(|row| Some((row["id"].as_i64()?, row["record_date"].clone())))
            .collect();
        let allowed: HashSet<i64> = dates.keys().copied().collect();
        let mut scores = Scores::default();
        let (mut paths, mut warnings) = (Vec::new(), Vec::new());
        let terms = fts_query(question);
        if !terms.is_empty() {
            let (scope, params) = Self::scope(spec);
            let hits = self.store.rows(
                &format!(
                    "SELECT words.rowid FROM words JOIN sections s ON s.id=words.rowid \
                     JOIN notes n ON n.id=s.note_id WHERE words MATCH ? AND {scope} \
                     ORDER BY rank LIMIT 60"
                ),
                params_from_iter(std::iter::once(&terms).chain(params.iter())),
            )?;
            let ids: Vec<i64> = hits
                .iter()
                .filter_map(|hit| hit["rowid"].as_i64())
                .filter(|id| allowed.contains(id))
                .take(60)
                .collect();
            scores.rank(&allowed, &ids, "단어", 1.0);
        }
        if mode != "lexical" && self.embedder.ready() && !allowed.is_empty() {
            let semantic = || -> Result<Vec<i64>> {
                // Outside tests the enum has one variant, so clippy sees an infallible match.
                #[cfg_attr(not(test), allow(clippy::infallible_destructuring_match))]
                let vector = match query_vector {
                    #[cfg(test)]
                    QueryVector::Compute => self
                        .embedder
                        .embed(&[question.to_string()])?
                        .into_iter()
                        .next(),
                    QueryVector::Given(vector) => vector,
                };
                let Some(vector) = vector else {
                    return invalid("No semantic search vector is available.");
                };
                // Filter before ranking: out-of-scope nearest neighbors cannot crowd out the scope.
                let ready = self.store.rows(
                    "SELECT s.id FROM sections s JOIN notes n ON n.id=s.note_id \
                     WHERE n.vector_state=?",
                    [self.embedder.key()],
                )?;
                let ids = ids_json(
                    ready
                        .iter()
                        .filter_map(|row| row["id"].as_i64())
                        .filter(|id| allowed.contains(id)),
                );
                let hits = self.store.rows(
                    "SELECT v.rowid,vec_distance_cosine(v.embedding,?) distance FROM vectors v \
                     WHERE v.rowid IN (SELECT value FROM json_each(?)) \
                     ORDER BY distance LIMIT 60",
                    (vector.as_slice(), ids),
                )?;
                Ok(hits
                    .iter()
                    .filter(|hit| hit["distance"].as_f64().is_some_and(|d| d < 0.65))
                    .filter_map(|hit| hit["rowid"].as_i64())
                    .collect())
            };
            match semantic() {
                Ok(ids) => scores.rank(&allowed, &ids, "의미", 0.5),
                Err(error) => warnings.push(format!(
                    "Semantic search is unavailable; keyword search was used instead ({}).",
                    python_name(&error)
                )),
            }
        } else if mode != "lexical" {
            warnings.push("Prepare the local embedding model to enable semantic search.".into());
        }
        if mode == "hybrid" && !scores.order.is_empty() {
            let seeds = scores.best(5);
            // Lock order: the store, then the ontology, everywhere.
            let _db = self.store.lock();
            let found = self.ontology.lock().neighbors(&self.store, &seeds)?;
            let mut related = Vec::new();
            for path in found
                .into_iter()
                .filter(|p| allowed.contains(&p.section_id))
            {
                if !related.contains(&path.section_id) {
                    related.push(path.section_id);
                }
                paths.push(json!({
                    "section_id": path.section_id,
                    "from": path.from,
                    "via": path.via,
                    "kind": "graph",
                }));
            }
            scores.rank(&allowed, &related, "관계", 0.15);
        }
        let mut ordered = scores.best(limit);
        if spec["intent"] == "compare" {
            let date = |sid: &i64| {
                let recorded = dates[sid].as_str().filter(|date| !date.is_empty());
                recorded.unwrap_or("9999").to_string()
            };
            ordered.sort_by_key(date);
        }
        let rows: HashMap<i64, Row> = self
            .eligible(spec, Some(&ordered), false)?
            .into_iter()
            .filter_map(|row| Some((row["id"].as_i64()?, row)))
            .collect();
        let mut evidence = Vec::new();
        for sid in &ordered {
            if let Some(row) = rows.get(sid) {
                evidence.push(self.source(row, &scores.routes[sid])?);
            }
        }
        Ok(Retrieved {
            evidence,
            paths,
            warnings,
            count: scores.order.len(),
        })
    }

    /// Keep only evidence whose current file still has the indexed text and version.
    /// A changed or unreadable source is marked pending and its path is returned.
    pub fn verify(&self, evidence: Vec<Row>) -> Result<(Vec<Row>, Vec<String>)> {
        let (mut verified, mut unavailable) = (Vec::new(), Vec::new());
        let mut cache: HashMap<String, String> = HashMap::new();
        for item in evidence {
            let path = text(&item, "path").to_string();
            let mut check = || -> Result<()> {
                let root = vault_root(&self.store)?;
                let rules: Vec<String> = self
                    .store
                    .get("excludes")?
                    .and_then(|value| serde_json::from_value(value).ok())
                    .unwrap_or_default();
                let Some(root) = root.filter(|_| !excluded(&path, &rules)) else {
                    return invalid("Excluded evidence");
                };
                if !cache.contains_key(&path) {
                    cache.insert(path.clone(), read_stable(&root, &path)?.0);
                }
                let current = &cache[&path];
                let rows = self.store.rows(
                    "SELECT hash,state,revision FROM notes WHERE id=?",
                    [text(&item, "note_id")],
                )?;
                if rows.first().is_none_or(|row| {
                    row["state"] != "ready" || row["revision"] != item["revision"]
                }) {
                    return invalid("Updating index");
                }
                let lines = split_lines(current);
                let start = item["start"].as_i64().unwrap_or(1).max(1) as usize - 1;
                let end = (item["end"].as_i64().unwrap_or(0).max(0) as usize).min(lines.len());
                let span = lines.get(start..end.max(start)).unwrap_or(&[]).join("\n");
                if digest(current) != text(&item, "note_hash")
                    || digest(&span) != text(&item, "hash")
                {
                    invalidate(&self.store, Some(std::slice::from_ref(&path)))?;
                    return invalid("Source text changed");
                }
                Ok(())
            };
            match check() {
                Ok(()) => verified.push(item),
                Err(Error::Db(error)) => return Err(Error::Db(error)),
                Err(_) => {
                    let known = self
                        .store
                        .rows("SELECT id FROM notes WHERE id=?", [text(&item, "note_id")])?;
                    if !known.is_empty() {
                        invalidate(&self.store, Some(std::slice::from_ref(&path)))?;
                    }
                    unavailable.push(path);
                }
            }
        }
        unavailable.sort();
        unavailable.dedup();
        Ok((verified, unavailable))
    }

    /// The fields of each passage that a model may read.
    pub fn model_evidence(evidence: &[Row]) -> Vec<Value> {
        evidence
            .iter()
            .map(|item| {
                json!({
                    "citation": item["citation"],
                    "text": item["text"],
                    "record_date": item["record_date"],
                    "heading": item["heading"],
                })
            })
            .collect()
    }
}
