//! The macOS folder chooser for the local server; it returns a path and indexes nothing.
//! Python reference: `app/folder_picker.py`.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::error::{Result, invalid};

static DIALOG: Mutex<()> = Mutex::new(());

const CHOOSE_FOLDER: &str = r#"on run argv
    try
        activate
        set chosenFolder to choose folder with prompt "Choose your Obsidian vault folder" ¬
            default location (POSIX file (item 1 of argv))
        return POSIX path of chosenFolder
    on error errorMessage number errorNumber
        if errorNumber is -128 then return ""
        error errorMessage number errorNumber
    end try
end run"#;

/// Run osascript with the script and the start folder as arguments, for up to five minutes.
/// Return the exit code and the standard output.
fn osascript(arguments: &[String]) -> io::Result<(i32, String)> {
    let mut child = Command::new("/usr/bin/osascript")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut output)?;
    }
    Ok((status.code().unwrap_or(1), output))
}

pub fn choose_vault_folder(initial_path: &str) -> Result<Option<String>> {
    choose_with(initial_path, cfg!(target_os = "macos"), osascript)
}

fn choose_with(
    initial_path: &str,
    macos: bool,
    run: impl FnOnce(&[String]) -> io::Result<(i32, String)>,
) -> Result<Option<String>> {
    if !macos {
        return invalid(
            "Finder folder selection is available on macOS. Enter the folder path manually.",
        );
    }
    let Some(_dialog) = DIALOG.try_lock() else {
        return invalid(
            "A folder selection window is already open. Choose a folder or cancel in that window.",
        );
    };
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let start = match initial_path {
        "" => home.clone(),
        "~" => home.clone(),
        path => path
            .strip_prefix("~/")
            .map_or_else(|| PathBuf::from(path), |rest| home.join(rest)),
    };
    let start = if start.is_absolute() && start.is_dir() {
        start
    } else {
        home
    };
    // Paths are argument data, never put into the AppleScript text or a shell command.
    let arguments = [
        "-e".to_string(),
        CHOOSE_FOLDER.to_string(),
        start.to_string_lossy().to_string(),
    ];
    match run(&arguments) {
        Ok((0, output)) => {
            let selected = output.strip_suffix('\n').unwrap_or(&output);
            if selected.is_empty() {
                return Ok(None);
            }
            let path: PathBuf = Path::new(selected).components().collect();
            if !path.is_absolute() || !path.is_dir() {
                return invalid("The selected folder was not found. Check its location.");
            }
            Ok(Some(path.to_string_lossy().to_string()))
        }
        Ok(_) => invalid(
            "Could not open the folder selection window. Enter the path manually or try again.",
        ),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            invalid("Folder selection timed out. Choose the Finder option again.")
        }
        Err(_) => invalid("Folder selection is unavailable. Enter the folder path manually."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests share the one-dialog lock, so they run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn folder_choice_passes_the_path_as_an_argument() {
        let _serial = SERIAL.lock();
        let folder = tempfile::tempdir().unwrap();
        let vault = folder
            .path()
            .canonicalize()
            .unwrap()
            .join(r#"내 투자 볼트 "quoted" $(literal)"#);
        std::fs::create_dir(&vault).unwrap();
        let shown = vault.to_string_lossy().to_string();
        let chosen = choose_with(&shown, true, |arguments| {
            assert_eq!(arguments, ["-e", CHOOSE_FOLDER, shown.as_str()]);
            assert!(!arguments[1].contains(&shown));
            Ok((0, format!("{shown}/\n")))
        });
        assert_eq!(chosen.unwrap(), Some(shown.clone()));
    }

    #[test]
    fn cancel_gives_no_path_and_an_invalid_start_uses_home() {
        let _serial = SERIAL.lock();
        let home = std::env::var("HOME").unwrap();
        let chosen = choose_with("relative/not-a-folder", true, |arguments| {
            assert_eq!(arguments[2], home);
            Ok((0, "\n".into()))
        });
        assert_eq!(chosen.unwrap(), None);
    }

    #[test]
    fn failures_release_the_dialog_and_a_second_dialog_is_refused() {
        let _serial = SERIAL.lock();
        let failed = choose_with("", true, |_| Ok((1, String::new())));
        assert!(failed.unwrap_err().to_string().contains("folder selection"));
        let timeout = choose_with("", true, |_| Err(io::Error::from(io::ErrorKind::TimedOut)));
        assert!(
            timeout
                .unwrap_err()
                .to_string()
                .contains("Folder selection timed out")
        );
        let held = DIALOG.lock();
        let second = choose_with("", true, |_| Ok((0, String::new())));
        assert!(second.unwrap_err().to_string().contains("already open"));
        drop(held);
        let other = choose_with("", false, |_| Ok((0, String::new())));
        assert!(other.unwrap_err().to_string().contains("macOS"));
    }
}
