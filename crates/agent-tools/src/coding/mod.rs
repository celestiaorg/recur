//! The native-harness coding tools (not served over MCP): Read, Edit, Write,
//! Glob, Grep, Bash.

pub mod bash;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod read;
pub mod write;

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

use crate::tool::ToolError;

pub(crate) const MAX_READ_LINES: usize = 2000;
pub(crate) const MAX_LINE_CHARS: usize = 2000;
pub(crate) const MAX_BASH_LINES: usize = 500;
pub(crate) const MAX_GREP_HITS: usize = 200;
pub(crate) const DEFAULT_BASH_WAIT: Duration = Duration::from_secs(2 * 60);
pub(crate) const MAX_BASH_WAIT: Duration = Duration::from_secs(10 * 60);

/// A NUL byte in the first 512 bytes.
pub(crate) fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(512)].contains(&0)
}

/// Truncates a line longer than `MAX_LINE_CHARS` runes, marking it with `…`.
pub(crate) fn clip_line(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

/// The managed data root (where a managed ripgrep lives).
pub(crate) fn data_dir() -> std::path::PathBuf {
    recur_store::paths::data_dir().unwrap_or_default()
}

/// The modification time each session last saw of each file it read or wrote,
/// for Edit and Write's guards.
// simplify: never pruned; an entry per file a session touched is small. Key by
// session with an LRU if long-running apps show growth.
static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Mutex::default);

/// (session, path) to the modification time the session last saw.
type Seen = HashMap<(String, String), Option<SystemTime>>;

fn mtime(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// `session` has seen `path` as it is now.
pub(crate) fn note_seen(session: &str, path: &str) {
    if !session.is_empty() {
        SEEN.lock()
            .insert((session.to_owned(), path.to_owned()), mtime(path));
    }
}

/// An existing file may change only once `session` has read it, and only as
/// it read it.
pub(crate) fn check_fresh(session: &str, path: &str) -> Result<(), ToolError> {
    if session.is_empty() || !std::path::Path::new(path).exists() {
        return Ok(());
    }
    match SEEN.lock().get(&(session.to_owned(), path.to_owned())) {
        None => Err("File has not been read yet. Read it first before writing to it.".into()),
        Some(seen) if *seen != mtime(path) => Err(
            "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it."
                .into(),
        ),
        Some(_) => Ok(()),
    }
}
