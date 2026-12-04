//! Resolve stored links to notes and passages without choosing between ambiguous notes.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::error::Result;
use crate::storage::{rows, text};

type Row = Map<String, Value>;

static HEADING_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\s*#{1,6}\s+[^\n]+\z").unwrap());

/// Collapse `.`, `..` and repeated `/`, as Python `posixpath.normpath` does.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let absolute = path.starts_with('/');
    for part in path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        if part == ".." && parts.last().is_some_and(|last| *last != "..") {
            parts.pop();
        } else if part != ".." || !absolute {
            parts.push(part);
        }
    }
    match (absolute, parts.is_empty()) {
        (true, _) => format!("/{}", parts.join("/")),
        (false, true) => ".".to_string(),
        (false, false) => parts.join("/"),
    }
}

fn without_md(path: &str) -> &str {
    path.strip_suffix(".md").unwrap_or(path)
}

fn anchors(sections: &[&Row], fragment: &str) -> Vec<i64> {
    let block = fragment
        .starts_with('^')
        .then(|| Regex::new(&format!(r"(?:\A|\s){}(?:\s|\z)", regex::escape(fragment))).unwrap());
    let matches: Vec<&&Row> = sections
        .iter()
        .filter(|section| match &block {
            Some(block) => block.is_match(text(section, "text")),
            None => {
                let heading = text(section, "heading");
                heading == fragment
                    || heading.replace(' ', "-").to_lowercase() == fragment.to_lowercase()
            }
        })
        .collect();
    let substantive: Vec<&&&Row> = matches
        .iter()
        .filter(|s| !HEADING_ONLY.is_match(text(s, "text")))
        .collect();
    let chosen = substantive
        .first()
        .map(|section| ***section)
        .or(matches.first().map(|s| **s));
    chosen
        .and_then(|section| section["id"].as_i64())
        .into_iter()
        .collect()
}

pub fn resolve_links(db: &Connection) -> Result<()> {
    let notes = rows(db, "SELECT * FROM notes WHERE state='ready'", [])?;
    let sections = rows(db, "SELECT * FROM sections", [])?;
    let mut by_path: HashMap<&str, &Row> = HashMap::new();
    let mut by_id: HashMap<&str, &Row> = HashMap::new();
    let mut names: HashMap<String, Vec<&Row>> = HashMap::new();
    for note in &notes {
        let path = text(note, "path");
        by_path.insert(without_md(path), note);
        by_id.insert(text(note, "id"), note);
        let stem = Path::new(path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        let aliases: Vec<String> = serde_json::from_str(text(note, "aliases")).unwrap_or_default();
        let mut own: BTreeSet<String> = aliases.into_iter().collect();
        own.insert(stem.to_string());
        own.insert(text(note, "title").to_string());
        for name in own {
            names.entry(name).or_default().push(note);
        }
    }
    let mut by_note: HashMap<&str, Vec<&Row>> = HashMap::new();
    for section in &sections {
        by_note
            .entry(text(section, "note_id"))
            .or_default()
            .push(section);
    }
    let links = rows(
        db,
        "SELECT l.*, n.path, n.id note_id FROM links l JOIN sections s ON s.id=l.section_id \
         JOIN notes n ON n.id=s.note_id",
        [],
    )?;
    let mut update =
        db.prepare("UPDATE links SET status=?,target_note=?,target_section=? WHERE id=?")?;
    for link in &links {
        let target = without_md(text(link, "target"));
        let mut candidates: Vec<&Row> = Vec::new();
        let mut state = "external_unverified";
        if text(link, "kind") != "external" {
            let parent = Path::new(text(link, "path"))
                .parent()
                .and_then(Path::to_str);
            let relative = match parent {
                _ if target.starts_with('/') => normalize(target),
                Some(parent) if !parent.is_empty() => normalize(&format!("{parent}/{target}")),
                _ => normalize(target),
            };
            if target.is_empty() {
                candidates.extend(by_id.get(text(link, "note_id")));
            } else if let Some(note) = by_path.get(relative.as_str()).or(by_path.get(target)) {
                candidates.push(note);
            } else if text(link, "kind") == "wiki" && !target.contains('/') {
                candidates = names.get(target).cloned().unwrap_or_default();
            }
            state = match candidates.len() {
                1 => "resolved",
                0 => "unresolved",
                _ => "ambiguous",
            };
        }
        let selected = (state == "resolved").then(|| text(candidates[0], "id"));
        let mut anchor = None;
        let fragment = text(link, "fragment");
        if let Some(selected) = selected.filter(|_| !fragment.is_empty()) {
            let own = by_note
                .get(selected)
                .map_or(&[][..], |sections| sections.as_slice());
            anchor = anchors(own, fragment).first().copied();
            if anchor.is_none() {
                state = "missing_anchor";
            }
        }
        update.execute((state, selected, anchor, link["id"].as_i64()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_relative_targets() {
        for (path, expected) in [
            ("a/./b//c", "a/b/c"),
            ("a/../b", "b"),
            ("../b", "../b"),
            ("a/..", "."),
            ("/a/../../b", "/b"),
        ] {
            assert_eq!(normalize(path), expected, "{path}");
        }
    }
}
