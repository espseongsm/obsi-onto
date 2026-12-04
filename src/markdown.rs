//! Parse source spans without modifying the Markdown or interpreting its instructions.
//! Word characters are letters, numbers and `_`, as in the Python implementation.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::dates::iso_date;
use crate::error::{Result, invalid};
use crate::frontmatter::{empty, load_metadata};
use crate::pyjson::{strings, text as py_text};

const DOMAINS: [(&str, &[&str]); 3] = [
    ("work", &["업무", "회의", "프로젝트"]),
    (
        "investment",
        &["투자", "매수", "매도", "주식", "기업", "ETF"],
    ),
    ("personal", &["개인", "일상", "생각", "원칙"]),
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

// The length limits (2,048 for a target or a label, 1,024 for a title) are checked after the
// match. Counted repetition in the pattern costs tens of megabytes of memory.
static WIKI: LazyLock<Regex> = LazyLock::new(|| regex(r"!?\[\[([^\[\]\n]+)\]\]"));
static MD_LINK: LazyLock<Regex> =
    LazyLock::new(|| regex(r"!?\[([^\[\]\n]*)\]\(([^\s)]+)(?:[ \t]+([^)\n]*))?\)"));
pub static WORDS: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{L}\p{N}_]+"));
static HANGUL: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[가-힣]+\z"));
static TAG_BEFORE: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{L}\p{N}_/#]\z"));
static TAG_NAME: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[\p{L}\p{N}_\-/]+"));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| regex(r"`[^`]*`"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(#{1,6})\s+(.+?)\s*#*\z"));

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub raw: String,
    pub target: String,
    pub fragment: String,
    pub kind: &'static str,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct Section {
    pub heading: String,
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub hash: String,
    pub tags: Vec<String>,
    pub domains: Vec<String>,
    pub links: Vec<Link>,
    pub embedding_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Parsed {
    pub title: String,
    pub aliases: Vec<String>,
    pub metadata: Map<String, Value>,
    pub record_date: Option<String>,
    pub date_source: Option<&'static str>,
    pub sections: Vec<Section>,
}

pub fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Keep words and Hangul bigrams so 조사 variants and two-syllable terms can match.
pub fn search_tokens(text: &str) -> String {
    let lower = text.to_lowercase();
    let words: Vec<&str> = WORDS
        .find_iter(&lower)
        .map(|found| found.as_str())
        .collect();
    let mut tokens: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    for word in words.iter().filter(|word| HANGUL.is_match(word)) {
        let characters: Vec<char> = word.chars().collect();
        tokens.extend(
            characters
                .windows(2)
                .map(|pair| pair.iter().collect::<String>()),
        );
    }
    tokens.join(" ")
}

/// The URL scheme, with the rules of Python `urlsplit`.
fn scheme(raw: &str) -> Option<String> {
    let url: String = raw
        .trim_start_matches(|character| character <= ' ')
        .chars()
        .filter(|character| !matches!(character, '\t' | '\r' | '\n'))
        .collect();
    let (name, _) = url.split_once(':')?;
    let valid = name.starts_with(|first: char| first.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    valid.then(|| name.to_lowercase())
}

pub fn links_in(text: &str, start_line: usize) -> Vec<Link> {
    let mut result = Vec::new();
    let size = |part: Option<regex::Match>| part.map_or(0, |part| part.as_str().chars().count());
    for (pattern, kind) in [(&*WIKI, "wiki"), (&*MD_LINK, "markdown")] {
        for found in pattern.captures_iter(text) {
            let inner = if kind == "wiki" { 1 } else { 2 };
            let too_long = size(found.get(inner)) > 2048
                || (kind == "markdown" && (size(found.get(1)) > 2048 || size(found.get(3)) > 1024));
            if too_long {
                continue;
            }
            let target = found[inner].split('|').next().unwrap_or("").trim();
            let target = target.trim_matches(|character| character == '<' || character == '>');
            let raw = percent_decode_str(target).decode_utf8_lossy().into_owned();
            let scheme = scheme(&raw);
            if scheme
                .as_deref()
                .is_some_and(|name| name != "http" && name != "https")
            {
                continue;
            }
            let (target, fragment) = raw.split_once('#').unwrap_or((&raw, ""));
            let before = &text[..found.get(0).map_or(0, |all| all.start())];
            result.push(Link {
                target: target.to_string(),
                fragment: fragment.to_string(),
                kind: if scheme.is_some() { "external" } else { kind },
                line: start_line + before.matches('\n').count(),
                raw: raw.clone(),
            });
        }
    }
    result
}

fn tags_in(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    for (index, _) in text.match_indices('#') {
        if TAG_BEFORE.is_match(&text[..index]) {
            continue;
        }
        if let Some(name) = TAG_NAME.find(&text[index + 1..]) {
            result.push(name.as_str().to_string());
        }
    }
    result
}

/// Lines as Python `str.splitlines()` gives them.
pub fn split_lines(text: &str) -> Vec<&str> {
    let boundary = |character: char| {
        matches!(
            character,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    };
    let mut lines: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut characters = text.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if !boundary(character) {
            continue;
        }
        lines.push(&text[start..index]);
        start = index + character.len_utf8();
        if character == '\r' && characters.next_if(|(_, next)| *next == '\n').is_some() {
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

struct Builder<'a> {
    tags: &'a [String],
    explicit_domains: Vec<String>,
    sections: Vec<Section>,
    heading: String,
    pending: Vec<&'a str>,
    first: usize,
    fenced: bool,
}

impl Builder<'_> {
    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let body = self.pending.join("\n");
        let searchable = if self.fenced {
            String::new()
        } else {
            INLINE_CODE
                .replace_all(&body, |code: &regex::Captures| {
                    code[0]
                        .chars()
                        .map(|c| if c == '\n' { '\n' } else { ' ' })
                        .collect::<String>()
                })
                .into_owned()
        };
        let tags: BTreeSet<String> = self
            .tags
            .iter()
            .cloned()
            .chain(tags_in(&searchable))
            .collect();
        let tags: Vec<String> = tags.into_iter().collect();
        let scope = format!("{} {}", self.heading, tags.join(" "));
        let domains = DOMAINS
            .iter()
            .filter(|(domain, terms)| {
                self.explicit_domains
                    .iter()
                    .any(|explicit| explicit == domain)
                    || terms.iter().any(|term| scope.contains(term))
            })
            .map(|(domain, _)| domain.to_string())
            .collect();
        self.sections.push(Section {
            heading: self.heading.clone(),
            start: self.first,
            end: self.first + self.pending.len() - 1,
            hash: digest(&body),
            links: links_in(&searchable, self.first),
            text: body,
            tags,
            domains,
            embedding_key: None,
        });
        self.pending.clear();
    }
}

pub fn parse_markdown(text: &str, path: &str, daily_pattern: &str) -> Result<Parsed> {
    let lines = split_lines(text);
    if lines.iter().any(|line| line.chars().count() > 16_384) {
        return invalid("Each line in a note must be no longer than 16,384 characters.");
    }
    let (mut metadata, mut offset) = (Map::new(), 0);
    if lines.first().is_some_and(|line| line.trim() == "---") {
        let Some(end) = (1..lines.len()).find(|index| lines[*index].trim() == "---") else {
            return invalid("Frontmatter is missing its closing --- delimiter.");
        };
        metadata = load_metadata(&lines[1..end].join("\n"))?;
        offset = end + 1;
    }
    let stem = Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let title = match metadata.get("title") {
        Some(value) if !empty(value) => py_text(value),
        _ => stem.to_string(),
    };
    let aliases = strings(metadata.get("aliases").or_else(|| metadata.get("alias")));
    let tags = strings(metadata.get("tags"));
    let mut record_date = metadata
        .get("date")
        .and_then(|value| iso_date(&py_text(value)));
    let mut date_source = record_date.is_some().then_some("frontmatter.date");
    if record_date.is_none() && !daily_pattern.is_empty() {
        let Ok(daily) = Regex::new(&format!(r"\A(?:{daily_pattern})\z")) else {
            return invalid("The daily note filename pattern is not valid.");
        };
        if daily.is_match(stem) {
            (record_date, date_source) = (iso_date(stem), Some("configured_filename"));
        }
    }
    let mut builder = Builder {
        tags: &tags,
        explicit_domains: strings(metadata.get("domain")),
        sections: Vec::new(),
        heading: String::new(),
        pending: Vec::new(),
        first: offset + 1,
        fenced: false,
    };
    if offset > 0 {
        builder.pending = lines[..offset].to_vec();
        builder.first = 1;
        builder.flush();
    }
    for (index, line) in lines.iter().enumerate().skip(offset) {
        let indented = line.trim_start();
        if indented.starts_with("```") || indented.starts_with("~~~") {
            builder.flush();
            builder.fenced = !builder.fenced;
            continue;
        }
        if !builder.fenced
            && let Some(found) = HEADING.captures(line)
        {
            builder.flush();
            builder.heading = found[2].to_string();
        }
        if line.trim().is_empty() {
            builder.flush();
            continue;
        }
        let size: usize = builder
            .pending
            .iter()
            .map(|kept| kept.chars().count() + 1)
            .sum();
        if !builder.pending.is_empty() && size + line.chars().count() > 600 {
            builder.flush();
        }
        if builder.pending.is_empty() {
            builder.first = index + 1;
        }
        builder.pending.push(line);
    }
    builder.flush();
    let sections = builder.sections;
    Ok(Parsed {
        title,
        aliases,
        metadata,
        record_date,
        date_source,
        sections,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAILY: &str = r"^\d{4}-\d{2}-\d{2}$";

    #[test]
    fn tokens_keep_words_and_hangul_pairs() {
        assert_eq!(
            search_tokens("프로젝트 Review_1 b-2"),
            "프로젝트 review_1 b 2 프로 로젝 젝트"
        );
    }

    #[test]
    fn splits_sections_with_lines_tags_domains_and_links() {
        let text = "---\ndomain: work\ntags: [a]\n---\n# 기록\n\n## 업무 ##\n검토 #태그/하위 `#코드` [[Other#업무|표시]]\n\
                    [문서](sub/Doc%20A.md#h) [web](https://example.com/x) [mail](mailto:a@b.c)\n\n```\n#fence [[No]]\n```\n끝\n";
        let parsed = parse_markdown(text, "notes/2026-09-21.md", DAILY).unwrap();
        assert_eq!(parsed.title, "2026-09-21");
        assert_eq!(parsed.record_date.as_deref(), Some("2026-09-21"));
        assert_eq!(parsed.date_source, Some("configured_filename"));
        let spans: Vec<(usize, usize, &str)> = parsed
            .sections
            .iter()
            .map(|s| (s.start, s.end, s.heading.as_str()))
            .collect();
        assert_eq!(
            spans,
            [
                (1, 4, ""),
                (5, 5, "기록"),
                (7, 9, "업무"),
                (12, 12, "업무"),
                (14, 14, "업무")
            ]
        );
        let body = &parsed.sections[2];
        assert_eq!(body.tags, ["a", "태그/하위"]);
        assert_eq!(body.domains, ["work"]);
        let links: Vec<(&str, &str, &str, usize)> = body
            .links
            .iter()
            .map(|l| (l.target.as_str(), l.fragment.as_str(), l.kind, l.line))
            .collect();
        assert_eq!(
            links,
            [
                ("Other", "업무", "wiki", 8),
                ("sub/Doc A.md", "h", "markdown", 9),
                ("https://example.com/x", "", "external", 9)
            ]
        );
        assert!(parsed.sections[3].links.is_empty() && parsed.sections[3].tags == ["a"]);
        assert_eq!(body.hash, digest(&body.text));
    }

    #[test]
    fn frontmatter_gives_title_aliases_and_date() {
        let parsed = parse_markdown(
            "---\ntitle: A기업\nalias: 에이\ndate: 2026-09-24\n---\n본문",
            "x.md",
            DAILY,
        )
        .unwrap();
        assert_eq!(
            (parsed.title.as_str(), parsed.aliases.as_slice()),
            ("A기업", &["에이".to_string()][..])
        );
        assert_eq!(parsed.date_source, Some("frontmatter.date"));
        assert!(parse_markdown("---\na: 1\n본문", "x.md", DAILY).is_err());
        assert!(parse_markdown(&"가".repeat(16_385), "x.md", DAILY).is_err());
    }

    #[test]
    fn long_paragraphs_split_near_600_characters() {
        let text = format!(
            "{}\n{}\n{}",
            "가".repeat(300),
            "나".repeat(299),
            "다".repeat(10)
        );
        let parsed = parse_markdown(&text, "x.md", "").unwrap();
        let spans: Vec<(usize, usize)> = parsed.sections.iter().map(|s| (s.start, s.end)).collect();
        assert_eq!(spans, [(1, 2), (3, 3)]);
    }
}
