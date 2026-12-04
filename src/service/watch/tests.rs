//! Native notifications, rescan flags and recovery after a stream error.
//! Python reference: `tests/test_api_watcher.py`.

use notify::event::{CreateKind, Flag, ModifyKind, RenameMode};
use notify::{Event, EventKind};

use super::*;
use crate::testing::{Fixture, wait_until};

fn rows(fixture: &Fixture, sql: &str) -> usize {
    fixture.rows(sql).len()
}

#[test]
fn the_watcher_indexes_create_modify_rename_and_delete() {
    let fixture = Fixture::new();
    let service = &fixture.service;
    service.start().unwrap();
    wait_until(|| service.watching());
    assert_eq!(service.status().unwrap()["watching"], true);
    let file = fixture.write("자동.md", "## 업무\n첫 저장");
    wait_until(|| {
        rows(
            &fixture,
            "SELECT id FROM notes WHERE path='자동.md' AND state='ready'",
        ) == 1
    });
    let original = fixture.rows("SELECT id FROM notes")[0]["id"].clone();
    for text in ["연속 저장 1", "연속 저장 2", "마지막 저장"] {
        std::fs::write(&file, format!("## 업무\n{text}")).unwrap();
    }
    wait_until(|| {
        rows(
            &fixture,
            "SELECT id FROM sections WHERE text LIKE '%마지막%'",
        ) == 1
            && rows(&fixture, "SELECT id FROM notes WHERE state='ready'") == 1
    });
    let moved = file.with_file_name("이동.md");
    std::fs::rename(&file, &moved).unwrap();
    wait_until(|| {
        rows(
            &fixture,
            "SELECT id FROM notes WHERE path='이동.md' AND state='ready'",
        ) == 1
    });
    assert_eq!(
        fixture.rows("SELECT id FROM notes")[0]["id"],
        original,
        "a rename keeps the note"
    );
    fixture.write("Private/비밀.md", "제외된 기록");
    std::fs::remove_file(&moved).unwrap();
    wait_until(|| rows(&fixture, "SELECT id FROM notes") == 0);
    service.clear().unwrap();
    assert!(!service.watching());
}

#[test]
fn a_rescan_flag_invalidates_everything_and_requests_a_deep_scan() {
    let fixture = Fixture::new();
    fixture.write("노트.md", "본문");
    fixture.reconcile();
    let service = &fixture.service;
    let failed = AtomicBool::new(false);
    let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
    service.notice(&fixture.root, Ok(rescan), &failed);
    let queue = service.queue.lock();
    assert!(queue.scan_due.is_some() && queue.deep);
    drop(queue);
    assert_eq!(
        rows(&fixture, "SELECT id FROM notes WHERE state='pending'"),
        1
    );
}

#[test]
fn folder_changes_rescan_and_excluded_or_other_files_are_ignored() {
    let fixture = Fixture::new();
    let service = &fixture.service;
    let failed = AtomicBool::new(false);
    let event = |kind: EventKind, path: &str| Event::new(kind).add_path(fixture.root.join(path));
    std::fs::create_dir(fixture.root.join("폴더")).unwrap();
    service.notice(
        &fixture.root,
        Ok(event(EventKind::Modify(ModifyKind::Any), "폴더")),
        &failed,
    );
    assert!(
        service.queue.lock().scan_due.is_none(),
        "a listing change does not rescan"
    );
    service.notice(
        &fixture.root,
        Ok(event(EventKind::Create(CreateKind::Folder), "폴더")),
        &failed,
    );
    assert!(service.queue.lock().scan_due.is_some());
    for path in ["Private/비밀.md", "그림.png", ".obsidian/workspace.md"] {
        service.notice(
            &fixture.root,
            Ok(event(EventKind::Create(CreateKind::File), path)),
            &failed,
        );
    }
    let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
    service.notice(&fixture.root, Ok(event(renamed, "노트.MD")), &failed);
    let pending: Vec<String> = service.queue.lock().pending.keys().cloned().collect();
    assert_eq!(pending, ["노트.MD"]);
}

#[test]
fn a_stream_error_reports_it_and_watches_again() {
    let fixture = Fixture::new();
    let service = &fixture.service;
    service.watch();
    assert!(service.watching());
    let flag = service.watch.lock().as_ref().unwrap().failed.clone();
    service.notice(&fixture.root, Err(notify::Error::generic("lost")), &flag);
    assert!(!service.watching());
    service.recover_watch();
    assert!(service.watching());
    assert_eq!(service.activity.lock().error.as_deref(), Some(STOPPED));
    assert!(service.queue.lock().scan_due.is_some());
}
