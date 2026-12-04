//! Metadata-only enumeration and stable, read-only local file access.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use regex::Regex;

use crate::config::resolve;
use crate::error::{Result, invalid};

const DEFAULT_EXCLUDES: [&str; 5] = [".obsidian", ".git", ".trash", "node_modules", ".venv"];
const UF_DATALESS: u32 = 0x4000_0000; // Darwin: do not hydrate iCloud placeholders to index them.
const MAX_NOTE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub signature: String,
    pub identity: String,
    pub available: bool,
}

/// Shell-style match: `*`, `?` and `[...]`; `*` also matches `/`.
fn fnmatch(name: &str, rule: &str) -> bool {
    let mut pattern = String::from(r"(?s)\A");
    let mut characters = rule.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '[' => {
                let rest: String = characters.clone().collect();
                match rest.char_indices().skip(1).find(|(_, c)| *c == ']') {
                    Some((end, _)) => {
                        let set = rest[..end].replace('\\', r"\\");
                        let set = match set.strip_prefix('!') {
                            Some(negated) => format!("^{negated}"),
                            None => set.replace('^', r"\^"),
                        };
                        pattern.push_str(&format!("[{set}]"));
                        characters.nth(rest[..end].chars().count());
                    }
                    None => pattern.push_str(r"\["),
                }
            }
            other => pattern.push_str(&regex::escape(&other.to_string())),
        }
    }
    pattern.push_str(r"\z");
    Regex::new(&pattern).is_ok_and(|compiled| compiled.is_match(name))
}

pub fn excluded(relative: &str, rules: &[String]) -> bool {
    relative
        .split('/')
        .any(|part| DEFAULT_EXCLUDES.contains(&part))
        || rules.iter().any(|rule| {
            let folder = rule.trim_end_matches('/');
            relative == folder
                || relative
                    .strip_prefix(folder)
                    .is_some_and(|rest| rest.starts_with('/'))
                || fnmatch(relative, rule)
        })
}

struct Stat {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    regular: bool,
    flags: u32,
}

impl Stat {
    fn of(metadata: &Metadata) -> Self {
        #[cfg(target_os = "macos")]
        let flags = std::os::macos::fs::MetadataExt::st_flags(metadata);
        #[cfg(not(target_os = "macos"))]
        let flags = 0;
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000
                + i128::from(metadata.mtime_nsec()),
            regular: metadata.file_type().is_file(),
            flags,
        }
    }

    /// Metadata of `name` in an open folder, without following a symbolic link.
    fn at(parent: &OwnedFd, name: &CString) -> Result<Self> {
        let mut raw: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `parent` is an open descriptor, `name` is NUL-terminated, `raw` is writable.
        let status = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                &mut raw,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        #[cfg(target_os = "macos")]
        let flags = raw.st_flags;
        #[cfg(not(target_os = "macos"))]
        let flags = 0;
        Ok(Self {
            dev: raw.st_dev as u64,
            ino: raw.st_ino as u64,
            size: raw.st_size as u64,
            mtime_ns: i128::from(raw.st_mtime) * 1_000_000_000 + i128::from(raw.st_mtime_nsec),
            regular: raw.st_mode & libc::S_IFMT == libc::S_IFREG,
            flags,
        })
    }

    fn signature(&self) -> String {
        format!("{}:{}:{}:{}", self.dev, self.ino, self.size, self.mtime_ns)
    }

    fn meta(&self) -> Meta {
        Meta {
            signature: self.signature(),
            identity: format!("{}:{}", self.dev, self.ino),
            available: self.flags & UF_DATALESS == 0,
        }
    }
}

/// Metadata of one file for a targeted update; nothing for a path that is not a regular file.
pub fn file_meta(path: &Path) -> std::io::Result<Option<Meta>> {
    let stat = Stat::of(&fs::metadata(path)?);
    Ok(stat.regular.then(|| stat.meta()))
}

pub fn safe_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = root.join(relative);
    if Path::new(relative).is_absolute() || !resolve(&path).starts_with(root) {
        return invalid("Paths outside the vault cannot be read.");
    }
    let mut current = Some(path.as_path());
    while let Some(part) = current.filter(|part| part.starts_with(root)) {
        if part
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return invalid("Symbolic links are not indexed.");
        }
        current = part.parent();
    }
    Ok(path)
}

fn visit(
    root: &Path,
    folder: &Path,
    rules: &[String],
    found: &mut BTreeMap<String, Meta>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(folder)?.collect::<std::io::Result<Vec<_>>>()? {
        let path = entry.path();
        let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type()?;
        if excluded(relative, rules) || kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if let Err(error) = visit(root, &path, rules, found) {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!(
                        "{}: {error}",
                        path.strip_prefix(root).unwrap_or(&path).display()
                    ),
                ));
            }
        } else if name.to_lowercase().ends_with(".md") {
            let stat = Stat::of(&entry.metadata()?);
            if stat.regular {
                found.insert(relative.to_string(), stat.meta());
            }
        } else if let Some(logical) = name.strip_suffix(".md.icloud") {
            let logical = format!("{}.md", logical.trim_start_matches('.'));
            let logical = Path::new(relative).with_file_name(logical);
            let placeholder = Meta {
                signature: "icloud".to_string(),
                identity: String::new(),
                available: false,
            };
            found.insert(logical.to_string_lossy().into_owned(), placeholder);
        }
    }
    Ok(())
}

/// Every Markdown file in the vault with its metadata, and the folders that could not be read.
pub fn scan(root: &Path, rules: &[String]) -> (BTreeMap<String, Meta>, Vec<String>) {
    let mut found = BTreeMap::new();
    if !root.is_dir() {
        return (found, vec!["The vault could not be accessed.".to_string()]);
    }
    let errors = match visit(root, root, rules, &mut found) {
        Ok(()) => Vec::new(),
        Err(error) => vec![error.to_string()],
    };
    (found, errors)
}

fn open_at(parent: Option<&OwnedFd>, name: &Path, flags: i32) -> Result<OwnedFd> {
    let Ok(name) = CString::new(name.as_os_str().as_bytes()) else {
        return invalid("Enter a file path inside the vault.");
    };
    let parent = parent.map_or(libc::AT_FDCWD, |folder| folder.as_raw_fd());
    // SAFETY: `name` is NUL-terminated; a successful call returns a descriptor that we own.
    let descriptor = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// Read a note and its signature. Every folder is opened without following links, anchored to
/// the vault, and the file identity is checked before and after the read.
pub fn read_stable(root: &Path, relative: &str) -> Result<(String, String)> {
    safe_path(root, relative)?;
    let parts: Vec<Component> = Path::new(relative).components().collect();
    if parts.is_empty()
        || !parts
            .iter()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return invalid("Enter a file path inside the vault.");
    }
    let folder = libc::O_RDONLY | libc::O_DIRECTORY;
    let mut parent = open_at(None, root, folder)?;
    for part in &parts[..parts.len() - 1] {
        parent = open_at(Some(&parent), Path::new(part), folder)?;
    }
    let name = Path::new(&parts[parts.len() - 1]);
    let Ok(c_name) = CString::new(name.as_os_str().as_bytes()) else {
        return invalid("Enter a file path inside the vault.");
    };
    let before = Stat::at(&parent, &c_name)?;
    if !before.regular {
        return invalid("Only regular Markdown files can be read.");
    }
    if before.size > MAX_NOTE_BYTES {
        return invalid("Each note must be no larger than 8 MiB.");
    }
    if before.flags & UF_DATALESS != 0 {
        return invalid("Waiting for iCloud download: the file is not available locally.");
    }
    let mut file = File::from(open_at(
        Some(&parent),
        name,
        libc::O_RDONLY | libc::O_NONBLOCK,
    )?);
    let opened = Stat::of(&file.metadata()?);
    if !opened.regular || opened.signature() != before.signature() {
        return invalid("The file is being replaced. It will be checked again.");
    }
    let mut raw = Vec::new();
    file.by_ref()
        .take(MAX_NOTE_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_NOTE_BYTES {
        return invalid("Each note must be no larger than 8 MiB.");
    }
    let after = Stat::of(&file.metadata()?);
    let current = Stat::at(&parent, &c_name)?;
    if after.signature() != before.signature() || current.signature() != before.signature() {
        return invalid("The file is being saved. It will be checked again.");
    }
    let Ok(text) = String::from_utf8(raw) else {
        return invalid("The note is not valid UTF-8 text.");
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok((
        text.replace("\r\n", "\n").replace('\r', "\n"),
        before.signature(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn rules(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn excludes_default_folders_paths_and_patterns() {
        assert!(excluded(".obsidian/app.md", &[]));
        assert!(excluded("a/.trash/b.md", &[]));
        let custom = rules(&["Private/", "drafts/*.md", "[!a]x.md"]);
        for path in ["Private", "Private/a.md", "drafts/a/b.md", "bx.md"] {
            assert!(excluded(path, &custom), "{path}");
        }
        for path in ["Privateer/a.md", "notes/a.md", "ax.md"] {
            assert!(!excluded(path, &custom), "{path}");
        }
    }

    #[test]
    fn scan_finds_markdown_and_skips_links_and_excluded_folders() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("sub/Private")).unwrap();
        fs::write(root.join("a.md"), "a").unwrap();
        fs::write(root.join("sub/B.MD"), "b").unwrap();
        fs::write(root.join("sub/Private/c.md"), "c").unwrap();
        fs::write(root.join("sub/note.txt"), "t").unwrap();
        fs::write(root.join("sub/.d.md.icloud"), "").unwrap();
        symlink(root.join("a.md"), root.join("link.md")).unwrap();
        let (found, errors) = scan(&root, &rules(&["sub/Private"]));
        assert!(errors.is_empty());
        assert_eq!(
            found.keys().collect::<Vec<_>>(),
            ["a.md", "sub/B.MD", "sub/d.md"]
        );
        assert!(found["a.md"].available && !found["sub/d.md"].available);
        assert_eq!(
            file_meta(&root.join("a.md")).unwrap().as_ref(),
            Some(&found["a.md"])
        );
    }

    #[test]
    fn reads_text_with_one_newline_form_and_rejects_links_and_outside_paths() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.md"), "\u{feff}한\r\n글\r끝").unwrap();
        let (text, signature) = read_stable(&root, "sub/a.md").unwrap();
        assert_eq!(text, "한\n글\n끝");
        assert_eq!(signature, scan(&root, &[]).0["sub/a.md"].signature);
        symlink(root.join("sub"), root.join("alias")).unwrap();
        symlink(root.join("sub/a.md"), root.join("link.md")).unwrap();
        fs::write(root.join("bad.md"), [0xff, 0xfe]).unwrap();
        for path in [
            "alias/a.md",
            "link.md",
            "../x.md",
            "/etc/hosts",
            "sub",
            "bad.md",
            "none.md",
        ] {
            assert!(read_stable(&root, path).is_err(), "{path}");
        }
    }
}
