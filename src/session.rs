use crate::document::EditorDocument;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::time::Duration;
use std::{env, fs, io, thread};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionTab {
    pub path: Option<PathBuf>,
    pub language: String,
    pub manual_language: bool,
    pub recovery_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionState {
    pub tabs: Vec<SessionTab>,
    pub active_index: usize,
    // Read older sessions, but only write the ordered tab list.
    #[serde(skip_serializing)]
    pub open_files: Vec<PathBuf>,
    #[serde(skip_serializing)]
    pub active_file: Option<PathBuf>,
}

pub fn data_dir() -> PathBuf {
    if let Some(v) = env::var_os("UMBRA_CONFIG_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    #[cfg(test)]
    {
        let tid: String = format!("{:?}", thread::current().id())
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let p = env::temp_dir().join(format!("umbra-test-config-{}-{tid}", std::process::id()));
        let _ = fs::create_dir_all(&p);
        return p;
    }
    #[cfg(not(test))]
    {
        if cfg!(windows) {
            if let Some(v) = env::var_os("APPDATA") {
                return PathBuf::from(v).join("Umbra");
            }
        }
        if let Some(v) = env::var_os("XDG_CONFIG_HOME") {
            if !v.is_empty() {
                return PathBuf::from(v).join("umbra");
            }
        }
        if let Some(v) = env::var_os("HOME") {
            return PathBuf::from(v).join(".config").join("umbra");
        }
        Path::new(".").join(".umbra")
    }
}

pub fn session_path() -> PathBuf {
    data_dir().join("session.json")
}

pub fn recovery_dir() -> PathBuf {
    data_dir().join("recovery")
}

pub fn project_embeddings_dir() -> PathBuf {
    data_dir().join("project-embeddings")
}

pub fn save_session(documents: &[EditorDocument], active: usize) -> io::Result<()> {
    let tabs: Vec<SessionTab> = documents
        .iter()
        .map(|d| SessionTab {
            path: d.path.clone(),
            language: d.language.clone(),
            manual_language: d.manual_language,
            recovery_id: d.dirty.then_some(d.id),
        })
        .collect();
    let state = SessionState {
        tabs,
        active_index: active.min(documents.len().saturating_sub(1)),
        ..SessionState::default()
    };
    let path = session_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&state).unwrap_or_default())
}

pub fn load_session() -> io::Result<SessionState> {
    let path = session_path();
    if !path.exists() {
        return Ok(SessionState::default());
    }
    serde_json::from_slice(&fs::read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Coalesced background recovery writer so typing never stalls on disk I/O.
enum RecoveryCmd {
    Write {
        dir: PathBuf,
        id: u64,
        path: Option<PathBuf>,
        language: String,
        text: String,
    },
    Clear {
        dir: PathBuf,
        id: u64,
        path: Option<PathBuf>,
    },
    RemoveFile {
        path: PathBuf,
    },
    Flush(Sender<()>),
}

fn recovery_sender() -> &'static Sender<RecoveryCmd> {
    static WRITER: OnceLock<Sender<RecoveryCmd>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<RecoveryCmd>();
        let _ = thread::Builder::new().name("umbra-recovery".into()).spawn(move || {
            let mut pending: HashMap<(PathBuf, u64), Option<(Option<PathBuf>, String, String)>> = HashMap::new();
            loop {
                let first = if pending.is_empty() {
                    match rx.recv() {
                        Ok(cmd) => Some(cmd),
                        Err(_) => break,
                    }
                } else {
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(cmd) => Some(cmd),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            flush_pending(&mut pending);
                            break;
                        }
                    }
                };

                if let Some(cmd) = first {
                    match cmd {
                        RecoveryCmd::Write { dir, id, path, language, text } => {
                            pending.insert((dir, id), Some((path, language, text)));
                        }
                        RecoveryCmd::Clear { dir, id, path } => {
                            pending.remove(&(dir.clone(), id));
                            if let Some(target) = &path {
                                pending.retain(|(d, _), action| {
                                    if d != &dir {
                                        return true;
                                    }
                                    !matches!(
                                        action,
                                        Some((Some(p), _, _)) if same_recovery_path(p, target)
                                    )
                                });
                            }
                            let _ = clear_recovery_sync(&dir, id);
                            if let Some(target) = &path {
                                let _ = clear_recovery_by_path_sync(&dir, target);
                            }
                        }
                        RecoveryCmd::RemoveFile { path } => {
                            if path.exists() {
                                let _ = fs::remove_file(&path);
                            }
                        }
                        RecoveryCmd::Flush(ack) => {
                            flush_pending(&mut pending);
                            let _ = ack.send(());
                        }
                    }
                } else {
                    flush_pending(&mut pending);
                }
            }
        });
        tx
    })
}

fn same_recovery_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn flush_pending(pending: &mut HashMap<(PathBuf, u64), Option<(Option<PathBuf>, String, String)>>) {
    for ((dir, id), action) in pending.drain() {
        match action {
            Some((path, language, text)) => {
                let _ = write_recovery_sync(&dir, id, path.as_deref(), &language, &text);
            }
            None => {
                let _ = clear_recovery_sync(&dir, id);
            }
        }
    }
}

fn write_recovery_sync(dir: &Path, id: u64, doc_path: Option<&Path>, language: &str, text: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{id}.recovery"));
    let header = serde_json::json!({ "path": doc_path, "language": language });
    fs::write(path, format!("{header}\n{text}"))
}

fn clear_recovery_sync(dir: &Path, id: u64) -> io::Result<()> {
    let path = dir.join(format!("{id}.recovery"));
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn clear_recovery_by_path_sync(dir: &Path, target: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let (doc_path, _, _) = parse_recovery(&raw);
        if doc_path.as_deref().is_some_and(|p| same_recovery_path(p, target)) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

pub fn write_recovery(document: &EditorDocument) -> io::Result<()> {
    if !document.dirty {
        return Ok(());
    }
    recovery_sender().send(RecoveryCmd::Write {
        dir: recovery_dir(),
        id: document.id,
        path: document.path.clone(),
        language: document.language.clone(),
        text: document.text.clone(),
    }).map_err(io::Error::other)
}

pub fn clear_recovery(id: u64) -> io::Result<()> {
    clear_recovery_for(id, None)
}

pub fn clear_recovery_for(id: u64, path: Option<&Path>) -> io::Result<()> {
    recovery_sender().send(RecoveryCmd::Clear {
        dir: recovery_dir(),
        id,
        path: path.map(Path::to_path_buf),
    })
    .map_err(io::Error::other)
}

pub fn remove_recovery_file(path: &Path) -> io::Result<()> {
    recovery_sender()
        .send(RecoveryCmd::RemoveFile {
            path: path.to_path_buf(),
        })
        .map_err(io::Error::other)
}

pub fn flush_recovery() {
    let (ack_tx, ack_rx) = mpsc::channel();
    if recovery_sender().send(RecoveryCmd::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_secs(2));
    }
}

pub fn read_recovery_by_id(id: u64) -> Option<(Option<PathBuf>, String, String)> {
    flush_recovery();
    let path = recovery_dir().join(format!("{id}.recovery"));
    Some(parse_recovery(&fs::read_to_string(path).ok()?))
}

fn parse_recovery(raw: &str) -> (Option<PathBuf>, String, String) {
    let (header, body) = raw.split_once('\n').unwrap_or(("{}", raw));
    let val = serde_json::from_str::<serde_json::Value>(header).ok();
    let doc_path = val
        .as_ref()
        .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(PathBuf::from));
    let language = val
        .as_ref()
        .and_then(|v| v.get("language").and_then(|l| l.as_str()))
        .unwrap_or("Plain Text")
        .to_owned();
    (doc_path, language, body.to_owned())
}

#[derive(Debug, Clone)]
pub struct RecoveryEntry {
    pub file: PathBuf,
    pub id: Option<u64>,
    pub path: Option<PathBuf>,
    pub language: String,
    pub body: String,
}

pub fn scan_recovery() -> io::Result<Vec<RecoveryEntry>> {
    flush_recovery();
    let dir = recovery_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file = entry.path();
        let id = file
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".recovery"))
            .and_then(|s| s.parse::<u64>().ok());
        let (path, language, body) = parse_recovery(&fs::read_to_string(&file)?);
        out.push(RecoveryEntry {
            file,
            id,
            path,
            language,
            body,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_never_write_to_user_home_config() {
        let dir = data_dir();
        let text = dir.to_string_lossy();
        assert!(!text.contains(".config/umbra"), "test data_dir leaked into home config: {text}");
    }

    #[test]
    fn old_sessions_still_open() {
        let state: SessionState = serde_json::from_str(r#"{"open_files":["notes.rs"],"active_file":"notes.rs"}"#).unwrap();
        assert_eq!(state.open_files, [PathBuf::from("notes.rs")]);
        assert_eq!(state.active_file.as_deref(), Some(Path::new("notes.rs")));
    }

    #[test]
    fn session_restores_ordered_untitled_and_saved_tabs() {
        let mut d1 = EditorDocument::untitled(101);
        d1.set_manual_language("Rust".into());
        d1.set_text("fn demo() {}".into());
        let d2 = EditorDocument::untitled(102);
        save_session(&[d1.clone(), d2], 1).unwrap();
        write_recovery(&d1).unwrap();
        flush_recovery();

        let loaded = load_session().unwrap();
        let saved = serde_json::to_value(&loaded).unwrap();
        assert!(saved.get("open_files").is_none());
        assert!(saved.get("active_file").is_none());
        assert_eq!(loaded.tabs.len(), 2);
        assert_eq!(loaded.active_index, 1);
        assert_eq!(loaded.tabs[0].language, "Rust");
        assert!(loaded.tabs[0].manual_language);
        let rec = read_recovery_by_id(101).unwrap();
        assert_eq!(rec.2, "fn demo() {}");
        clear_recovery(101).unwrap();
        flush_recovery();
    }

    #[test]
    fn clear_recovery_for_removes_stale_ids_with_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("discarded.py");
        fs::write(&file, "original\n").unwrap();

        let mut old = EditorDocument::open(707, &file).unwrap();
        old.set_text("unsaved old edit\n".into());
        write_recovery(&old).unwrap();
        flush_recovery();
        assert!(read_recovery_by_id(707).is_some());

        // Discarding under a new document ID (e.g. after restart) must still clear 707.recovery.
        clear_recovery_for(1, Some(&file)).unwrap();
        flush_recovery();
        assert!(read_recovery_by_id(707).is_none());
    }
}
