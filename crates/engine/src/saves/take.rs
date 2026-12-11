//! Taking a save. Parts are written below `<data>/outgoing/<workspace>/<take>/` for the caller
//! to read in pieces; what the caller has is only named.
//!
//! The rows are one snapshot of the database, read before the code: a save taken in mid-turn may
//! have code its chat does not mention yet, never the reverse. The two agree exactly while the
//! workspace is quiesced, which is when a move takes its last one.

use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_domain::{
    Agent, SAVE_FORMAT, SAVE_PIECE, SaveCode, SaveHave, SaveManifest, SavePart, SaveSkipped,
    Workspace,
};
use recur_git::CodeState;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::Engine;
use crate::core::{EngineError, Result};

/// The bundle's part.
pub(crate) const CODE_PART: &str = "code";
pub(crate) const EDITOR_PART: &str = "editor";
pub(crate) const QUESTIONS_PART: &str = "questions/000000";
/// Folders of `<data>/workspaces/<id>` that a save carries.
const FOLDERS: [&str; 4] = ["artifacts", "attachments", "screenshots", super::cli::CLI];
const EDITOR_FILE: &str = "editor-session.json.gz";
/// A take a Manager stopped reading is kept this long.
const TAKE_AGE: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    Parts,
    /// Only what the save would say.
    Digest,
}

/// What in stored text is this machine's: paths of the worktree and of the workspace's data
/// folder, and where a row may name it, the workspace's id. U+FDD0 is no character, so no text
/// has it.
pub(crate) struct Tokens {
    pairs: Vec<(String, &'static str)>,
}

const WORKTREE: &str = "\u{fdd0}worktree\u{fdd0}";
const FOLDER: &str = "\u{fdd0}folder\u{fdd0}";
const RELATIVE: &str = "\u{fdd0}relative\u{fdd0}";
const ID: &str = "\u{fdd0}id\u{fdd0}";

impl Tokens {
    pub fn new(data_dir: &Path, worktree: &str, id: &str, with_id: bool) -> Self {
        let folder = data_dir.join("workspaces").join(id);
        let mut pairs = Vec::new();
        for (path, token) in [
            (folder.to_string_lossy().into_owned(), FOLDER),
            (worktree.trim_end_matches('/').to_owned(), WORKTREE),
        ] {
            if path.len() < 2 {
                continue;
            }
            // macOS names the same folder with and without /private.
            let real = std::fs::canonicalize(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            pairs.push((json_text(&path), token));
            if !real.is_empty() && real != path {
                pairs.push((json_text(&real), token));
            }
        }
        pairs.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        pairs.push((format!("workspaces/{}", json_text(id)), RELATIVE));
        if with_id {
            pairs.push((json_text(id), ID));
        }
        Self { pairs }
    }

    /// JSON text with this machine's names taken out.
    pub fn out(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (find, token) in &self.pairs {
            if text.contains(find.as_str()) {
                text = replace_whole(&text, find, token);
            }
        }
        text
    }

    /// JSON text with this machine's names put in.
    pub fn back(&self, text: &str) -> String {
        if !text.contains('\u{fdd0}') {
            return text.to_owned();
        }
        let mut text = text.to_owned();
        let mut seen = HashSet::new();
        for (find, token) in &self.pairs {
            if seen.insert(*token) {
                text = text.replace(token, find);
            }
        }
        text
    }
}

/// `s` as it stands inside a JSON string.
fn json_text(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_default();
    quoted.trim_matches('"').to_owned()
}

/// Replaces `find` where it is not part of a longer name.
fn replace_whole(text: &str, find: &str, with: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before: Option<char> = None;
    while let Some(i) = rest.find(find) {
        let (head, tail) = (&rest[..i], &rest[i + find.len()..]);
        let prev = head.chars().next_back().or(before);
        let mut next = tail.chars();
        let inside = match (next.next(), next.next()) {
            (Some('.'), Some(c)) => word(c),
            (Some(c), _) => word(c),
            (None, _) => false,
        };
        out.push_str(head);
        if inside || (!find.starts_with('/') && prev.is_some_and(|c| word(c) || c == '.')) {
            out.push_str(find);
        } else {
            out.push_str(with);
        }
        before = find.chars().next_back();
        rest = tail;
    }
    out.push_str(rest);
    out
}

pub(crate) fn io_err(e: impl std::fmt::Display) -> EngineError {
    EngineError(e.to_string())
}

pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// A new file only this user can read, on disk when it returns.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

pub fn is_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether an id is one path component.
pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\', '\0'])
}

/// Collects a save's parts.
struct Parts {
    dir: PathBuf,
    have: HashSet<String>,
    write: bool,
    written: HashSet<String>,
    list: Vec<SavePart>,
    skipped: Vec<SaveSkipped>,
    /// name → hash of what it says.
    says: Vec<(String, String)>,
}

impl Parts {
    /// JSON lines, compressed.
    fn rows(&mut self, name: &str, raw: &[u8]) -> std::io::Result<()> {
        if let Some(bytes) = says(name, raw) {
            let bytes = bytes.as_deref().unwrap_or(raw);
            self.says
                .push((name.to_owned(), recur_base::hex(Sha256::digest(bytes))));
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(raw)?;
        self.bytes(name, &gz.finish()?)
    }

    fn bytes(&mut self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let sha = recur_base::hex(Sha256::digest(bytes));
        if self.write && !self.have.contains(&sha) && self.written.insert(sha.clone()) {
            write_private(&self.dir.join(&sha), bytes)?;
        }
        self.list.push(SavePart {
            name: name.to_owned(),
            sha256: sha,
            size: bytes.len() as i64,
        });
        Ok(())
    }

    /// A file as it is, read once and in pieces.
    fn file(&mut self, name: &str, path: &Path) -> std::io::Result<()> {
        let mut src = std::fs::File::open(path)?;
        let tmp = self.dir.join("copying");
        let mut out = match self.write {
            true => Some(std::fs::File::create(&tmp)?),
            false => None,
        };
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut size = 0i64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            size += n as i64;
            if let Some(f) = &mut out {
                f.write_all(&buf[..n])?;
            }
        }
        let sha = recur_base::hex(hash.finalize());
        if let Some(f) = out {
            if self.have.contains(&sha) || !self.written.insert(sha.clone()) {
                std::fs::remove_file(&tmp)?;
            } else {
                f.sync_all()?;
                std::fs::rename(&tmp, self.dir.join(&sha))?;
            }
        }
        self.says.push((name.to_owned(), sha.clone()));
        self.list.push(SavePart {
            name: name.to_owned(),
            sha256: sha,
            size,
        });
        Ok(())
    }

    fn folder(&mut self, root: &Path, rel: &str, max: u64) -> std::io::Result<()> {
        let Ok(dir) = std::fs::read_dir(root.join(rel)) else {
            return Ok(());
        };
        let mut names: Vec<_> = dir.filter_map(Result::ok).collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for e in names {
            let file = e.file_name();
            let Some(file) = file.to_str() else { continue };
            let (path, at) = (e.path(), format!("{rel}/{file}"));
            let m = std::fs::symlink_metadata(&path)?;
            let mut skip = |reason: String| {
                self.skipped.push(SaveSkipped {
                    path: at.clone(),
                    reason,
                })
            };
            if m.is_dir() {
                self.folder(root, &at, max)?;
            } else if !m.is_file() || recur_git::secret_path(file.as_bytes()) {
                skip("not carried".into());
            } else if m.len() > max {
                skip(format!("larger than {} MB", max >> 20));
            } else {
                match self.file(&format!("file/{at}"), &path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    r => r?,
                }
            }
        }
        Ok(())
    }
}

/// What a part says about the workspace, for the digest: `None` is nothing, `Some(None)` its
/// bytes. Read marks, counters and the activity log change without the workspace changing, and
/// parked questions end with the process that has them.
fn says(name: &str, raw: &[u8]) -> Option<Option<Vec<u8>>> {
    let lines = |f: &dyn Fn(&str) -> Option<Vec<u8>>| {
        let text = String::from_utf8_lossy(raw);
        let mut out = Vec::new();
        for l in text.lines() {
            out.extend(f(l).unwrap_or_else(|| l.as_bytes().to_vec()));
            out.push(b'\n');
        }
        Some(Some(out))
    };
    match name.split('/').next().unwrap_or_default() {
        "inbox" | "events" | "questions" => None,
        "agents" => lines(&|l| {
            let mut a: Agent = serde_json::from_str(l).ok()?;
            a.unseen = false;
            serde_json::to_vec(&a).ok()
        }),
        "workspace" => lines(&|l| {
            let w: Workspace = serde_json::from_str(l).ok()?;
            serde_json::to_vec(&Workspace {
                behind_base: 0,
                diff: Default::default(),
                last: String::new(),
                last_activity_at: 0,
                last_viewed_at: 0,
                seen_activity_at: 0,
                elapsed_label: String::new(),
                project_id: String::new(),
                ..w
            })
            .ok()
        }),
        "prs" => lines(&|l| {
            let p: recur_domain::Pr = serde_json::from_str(l).ok()?;
            serde_json::to_vec(&p.pending_comments).ok()
        }),
        _ => Some(None),
    }
}

/// Drops what belongs to files that may hold credentials, whose unsaved text is in here too.
fn without_credentials(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| !recur_git::secret_path(k.as_bytes()));
            m.values_mut().for_each(without_credentials);
        }
        Value::Array(a) => {
            a.retain(|v| {
                v.as_str()
                    .is_none_or(|s| !recur_git::secret_path(s.as_bytes()))
            });
            a.iter_mut().for_each(without_credentials);
        }
        _ => {}
    }
}

pub(crate) fn encode_paths(paths: &[Vec<u8>]) -> String {
    let mut raw = Vec::new();
    for p in paths {
        raw.extend_from_slice(p);
        raw.push(0);
    }
    STANDARD.encode(raw)
}

pub(crate) fn decode_paths(s: &str) -> Result<Vec<Vec<u8>>> {
    Ok(STANDARD
        .decode(s)
        .map_err(io_err)?
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

fn code_of(s: &CodeState, base_branch: &str) -> SaveCode {
    SaveCode {
        object_format: s.object_format.clone(),
        branch: s.branch.clone(),
        head: s.head.clone(),
        index: s.index.clone(),
        worktree: s.worktree.clone(),
        base_branch: base_branch.to_owned(),
        base: s.base.clone(),
        upstream: s.upstream.clone(),
        intent_to_add: encode_paths(&s.flags.intent_to_add),
        assume_unchanged: encode_paths(&s.flags.assume_unchanged),
        skip_worktree: encode_paths(&s.flags.skip_worktree),
        bundle: None,
    }
}

impl Engine {
    pub(crate) fn outgoing_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("outgoing").join(id)
    }

    pub(crate) fn save_lock(&self, id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.own
            .serial
            .lock()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    /// Takes a save of the workspace as it is. Parts and commits in `have` are only named; the
    /// rest waits to be read with [`Engine::read_save_part`].
    pub async fn take_save(&self, id: &str, have: &SaveHave) -> Result<SaveManifest> {
        if let Some(r @ recur_domain::Refusal::Moved(_)) = self.refusal(id) {
            return Err(r.into());
        }
        self.take(id, have, Want::Parts).await
    }

    pub(crate) async fn take(&self, id: &str, have: &SaveHave, want: Want) -> Result<SaveManifest> {
        if !safe_id(id) {
            return Err("not a workspace".into());
        }
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        let ws = self.movable_workspace(id)?;
        let dir = self.outgoing_dir(id);
        prune_takes(&dir);
        let dir = dir.join(uuid::Uuid::now_v7().simple().to_string());
        private_dir(&dir).map_err(io_err)?;
        let out = self.take_into(&ws, have, want, &dir).await;
        if out.is_err() || want == Want::Digest {
            let _ = std::fs::remove_dir_all(&dir);
        }
        out
    }

    async fn take_into(
        &self,
        ws: &Workspace,
        have: &SaveHave,
        want: Want,
        dir: &Path,
    ) -> Result<SaveManifest> {
        let id = ws.id.clone();
        let proj = self
            .store
            .project(&ws.project_id)
            .ok_or_else(|| EngineError(format!("project {:?} not found", ws.project_id)))?;
        let base = [&ws.base_branch, &proj.base_branch]
            .into_iter()
            .find(|b| !b.is_empty())
            .cloned()
            .unwrap_or_else(|| "main".into());
        let mark = self.save_mark(&id);
        let mut parts = Parts {
            dir: dir.to_owned(),
            have: have.parts.iter().cloned().collect(),
            write: want == Want::Parts,
            written: HashSet::new(),
            list: Vec::new(),
            skipped: Vec::new(),
            says: Vec::new(),
        };
        let questions: Vec<_> = self.ask_users.questions_of(&id);
        let (eng, w) = (self.arc(), ws.clone());
        let mut parts = tokio::task::spawn_blocking(move || -> Result<Parts> {
            let paths = Tokens::new(&eng.data_dir, &w.worktree_path, &w.id, false);
            let ids = Tokens::new(&eng.data_dir, &w.worktree_path, &w.id, true);
            eng.store
                .export_workspace(
                    &w.id,
                    &|t| paths.out(t),
                    &|t| ids.out(t),
                    &mut |name, raw| parts.rows(name, raw),
                )
                .map_err(io_err)?;
            if !questions.is_empty() {
                let mut raw = String::new();
                for q in &questions {
                    raw.push_str(&ids.out(&serde_json::to_string(q).map_err(io_err)?));
                    raw.push('\n');
                }
                parts.rows(QUESTIONS_PART, raw.as_bytes()).map_err(io_err)?;
            }
            let folder = eng.data_dir.join("workspaces").join(&w.id);
            eng.keep_cli_sessions(&w.id);
            if let Ok(f) = std::fs::File::open(folder.join(EDITOR_FILE)) {
                let mut raw = String::new();
                flate2::read::GzDecoder::new(f)
                    .read_to_string(&mut raw)
                    .map_err(io_err)?;
                let mut v: Value = serde_json::from_str(&raw).map_err(io_err)?;
                without_credentials(&mut v);
                parts
                    .rows(EDITOR_PART, ids.out(&v.to_string()).as_bytes())
                    .map_err(io_err)?;
            }
            for f in FOLDERS {
                parts
                    .folder(&folder, f, recur_git::SAVE_MAX_FILE)
                    .map_err(io_err)?;
            }
            Ok(parts)
        })
        .await
        .map_err(io_err)??;
        self.fault("take:rows").await;

        let (state, skipped) =
            recur_git::capture(&ws.worktree_path, dir, &id, &base, recur_git::SAVE_MAX_FILE)
                .await
                .map_err(|e| EngineError(format!("the code cannot be saved: {e}")))?;
        parts
            .skipped
            .extend(skipped.into_iter().map(|s| SaveSkipped {
                path: s.path,
                reason: s.reason,
            }));
        let prefix = format!("{}{id}/", recur_git::CHECKPOINT_REF_PREFIX);
        let mut checkpoints = recur_git::refs_below(&ws.worktree_path, &prefix)
            .await
            .map_err(io_err)?;
        // simplify: such a checkpoint stays behind whole, so its turn cannot be undone elsewhere.
        // Rewriting its tree would carry the rest of it.
        let oids: Vec<&str> = checkpoints.iter().map(|(_, oid)| oid.as_str()).collect();
        let left = recur_git::with_left_behind(&ws.worktree_path, &oids, recur_git::SAVE_MAX_FILE)
            .await
            .map_err(io_err)?;
        checkpoints.retain(|(_, oid)| !left.contains(oid));
        for (n, chunk) in checkpoints.chunks(256).enumerate() {
            let mut raw = String::new();
            for (r, oid) in chunk {
                raw.push_str(&format!("{oid} {}\n", &r[prefix.len()..]));
            }
            parts
                .rows(&format!("checkpoints/{n:06}"), raw.as_bytes())
                .map_err(io_err)?;
        }
        let mut code = code_of(&state, &base);
        let digest = digest(&mut parts.says, &code);
        if want == Want::Parts {
            let saved = format!("{}{id}/", recur_git::SAVE_REF_PREFIX);
            let mut refs = vec![format!("{saved}worktree")];
            if !state.base.is_empty() {
                refs.push(format!("{saved}base"));
            }
            // A turn that goes on moves its own meanwhile: what is listed is what goes along.
            refs.extend(checkpoints.into_iter().flat_map(|(r, oid)| [r, oid]));
            self.fault("take:listed").await;
            let file = dir.join("bundle");
            if recur_git::bundle(&ws.worktree_path, &refs, &have.commits, &file)
                .await
                .map_err(|e| EngineError(format!("the code cannot be saved: {e}")))?
            {
                let before = parts.list.len();
                let mut p = tokio::task::spawn_blocking(move || {
                    let r = parts.file(CODE_PART, &file);
                    let _ = std::fs::remove_file(&file);
                    r.map(|()| parts)
                })
                .await
                .map_err(io_err)?
                .map_err(io_err)?;
                code.bundle = p.list.drain(before..).next();
                parts = p;
            }
        }
        Ok(SaveManifest {
            format: SAVE_FORMAT,
            schema: recur_store::latest_schema_version(),
            workspace_id: id.clone(),
            generation: ws.generation,
            taken_at: chrono::Utc::now().timestamp_millis(),
            mark,
            digest,
            title: ws.short.clone(),
            parts: parts.list,
            code,
            skipped: parts.skipped,
        })
    }

    /// A piece of a part of this workspace's takes, as base64. Empty past its end.
    pub async fn read_save_part(&self, id: &str, sha256: &str, offset: i64) -> Result<String> {
        if !safe_id(id) || !is_sha(sha256) {
            return Err("not a part of a save".into());
        }
        let (dir, sha) = (self.outgoing_dir(id), sha256.to_owned());
        tokio::task::spawn_blocking(move || -> Result<String> {
            let takes = std::fs::read_dir(&dir).map_err(io_err)?;
            let path = takes
                .filter_map(std::result::Result::ok)
                .map(|e| e.path().join(&sha))
                .find(|p| p.is_file())
                .ok_or("that part is not waiting here: take the save again")?;
            read_piece(&path, offset).map_err(io_err)
        })
        .await
        .map_err(io_err)?
    }
}

pub fn read_piece(path: &Path, offset: i64) -> std::io::Result<String> {
    use std::io::{Seek as _, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(u64::try_from(offset).unwrap_or(0)))?;
    let mut buf = Vec::new();
    f.take(SAVE_PIECE as u64).read_to_end(&mut buf)?;
    Ok(STANDARD.encode(buf))
}

fn digest(says: &mut [(String, String)], code: &SaveCode) -> String {
    says.sort();
    let mut h = Sha256::new();
    for (name, sha) in says.iter() {
        h.update(format!("{name} {sha}\n"));
    }
    for s in [
        &code.branch,
        &code.head,
        &code.index,
        &code.worktree,
        &code.intent_to_add,
        &code.assume_unchanged,
        &code.skip_worktree,
    ] {
        h.update(s);
        h.update("\n");
    }
    recur_base::hex(h.finalize())
}

/// The last take may still be read; older ones go.
fn prune_takes(dir: &Path) {
    let mut takes: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    takes.sort();
    let keep = takes.len().saturating_sub(1);
    for (i, t) in takes.iter().enumerate() {
        let old = std::fs::metadata(t)
            .and_then(|m| m.modified())
            .is_ok_and(|m| {
                SystemTime::now()
                    .duration_since(m)
                    .is_ok_and(|d| d > TAKE_AGE)
            });
        if i < keep || old {
            let _ = std::fs::remove_dir_all(t);
        }
    }
}
