//! A worktree's code as git objects, for saves (`docs/places.md`): the branch tip, the index and
//! the working tree, carried as bundles between repositories.
//!
//! The state is two commits on HEAD: the index's tree, and on it the working tree's. They are
//! deterministic, so an unchanged worktree gives the same commits. [`capture`] stages in private
//! index copies and writes only objects and refs under [`SAVE_REF_PREFIX`]; the user's index,
//! stash, reflogs and branches are never written. [`restore`] compares and checks out by object
//! id and adds nothing again, so filters and line endings of the destination cannot change what
//! is staged.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::AsyncBufReadExt as _;

use crate::command::command;
use crate::error::{Error, Result};

/// The namespace of a workspace's save refs: `<prefix><workspace id>/…`.
pub const SAVE_REF_PREFIX: &str = "refs/recur/saves/";

/// Files larger than this are left behind and named.
pub const SAVE_MAX_FILE: u64 = 100 << 20;

const CAPTURE_TRIES: usize = 3;
/// Longer than any change of a ref takes.
const LOCKED: Duration = Duration::from_secs(10);

const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Recur"),
    ("GIT_AUTHOR_EMAIL", "save@recur.local"),
    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ("GIT_COMMITTER_NAME", "Recur"),
    ("GIT_COMMITTER_EMAIL", "save@recur.local"),
    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
];

/// Neither the user's hooks nor their index daemons take part.
const QUIET: [&str; 12] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "advice.addEmbeddedRepo=false",
    "-c",
    "core.quotePath=false",
];

/// Something a save leaves behind, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

/// Entries git keeps only in the index, as raw paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexFlags {
    pub intent_to_add: Vec<Vec<u8>>,
    pub assume_unchanged: Vec<Vec<u8>>,
    pub skip_worktree: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeState {
    /// `sha1` or `sha256`.
    pub object_format: String,
    /// Empty on a detached HEAD.
    pub branch: String,
    /// Empty on an unborn branch.
    pub head: String,
    /// The commit of the index, on HEAD.
    pub index: String,
    /// The commit of the working tree, on `index`.
    pub worktree: String,
    /// The base branch's tip ("" when it does not resolve).
    pub base: String,
    /// `remote/branch` ("" = none).
    pub upstream: String,
    pub flags: IndexFlags,
}

/// Whether a file name is one that holds credentials. Such a file is in a save only as far as it
/// is committed.
pub fn secret_path(path: &[u8]) -> bool {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    let name = String::from_utf8_lossy(name).to_lowercase();
    if let Some(rest) = name.strip_prefix(".env") {
        return ![".example", ".sample", ".template", ".dist", ".defaults"]
            .iter()
            .any(|e| rest.ends_with(e));
    }
    [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
        .iter()
        .any(|e| name.ends_with(e))
        || [
            "id_rsa",
            "id_dsa",
            "id_ecdsa",
            "id_ed25519",
            ".netrc",
            ".pgpass",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
        ]
        .contains(&name.as_str())
}

/// Takes the worktree's code state. `scratch` holds the private index copies. Refuses what git
/// cannot say in two trees (a merge, rebase or conflict in progress); what it can say but not
/// carry is in the second result.
pub async fn capture(
    worktree: &str,
    scratch: &Path,
    workspace_id: &str,
    base: &str,
    max_file: u64,
) -> Result<(CodeState, Vec<Skipped>)> {
    private_dir(scratch)?;
    let mut last = Error::msg("the files kept changing while they were read");
    for _ in 0..CAPTURE_TRIES {
        if let Some(op) = in_progress(worktree).await? {
            return Err(Error::msg(format!("{op} is in progress")));
        }
        let before = head_of(worktree).await;
        match capture_once(worktree, scratch, base, max_file).await {
            Ok(r) if head_of(worktree).await == before => {
                set_refs(worktree, workspace_id, &r.0).await?;
                return Ok(r);
            }
            Ok(_) => {}
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Those of `commits` (with one parent or none) that add what a save leaves behind.
pub async fn with_left_behind(
    repo: &str,
    commits: &[&str],
    max_file: u64,
) -> Result<HashSet<String>> {
    if commits.is_empty() {
        return Ok(HashSet::new());
    }
    let args = [
        "diff-tree",
        "--stdin",
        "--root",
        "-r",
        "-z",
        "--raw",
        "--no-abbrev",
        "--no-renames",
    ];
    let out = git(repo, &[], &args, Some(lines(commits))).await?;
    let mut found = HashSet::new();
    let mut blobs: Vec<(&str, &str)> = Vec::new();
    let mut commit = "";
    let mut records = out.split(|b| *b == 0);
    while let Some(rec) = records.next() {
        let Ok(rec) = std::str::from_utf8(rec) else {
            return Err(Error::msg("git diff-tree: unexpected output"));
        };
        let Some(raw) = rec.strip_prefix(':') else {
            commit = rec;
            continue;
        };
        let path = records.next().unwrap_or_default();
        let fields: Vec<&str> = raw.split(' ').collect();
        let [_, mode, _, oid, _] = fields[..] else {
            return Err(Error::msg("git diff-tree: unexpected output"));
        };
        if !mode.starts_with("10") {
            continue;
        }
        if secret_path(path) {
            found.insert(commit.to_owned());
        } else {
            blobs.push((commit, oid));
        }
    }
    let oids: Vec<&str> = blobs.iter().map(|(_, oid)| *oid).collect();
    let args = ["cat-file", "--batch-check=%(objectsize)"];
    let sizes = git(repo, &[], &args, Some(lines(&oids))).await?;
    for ((commit, _), size) in blobs.iter().zip(String::from_utf8_lossy(&sizes).lines()) {
        if size.parse::<u64>().is_ok_and(|n| n > max_file) {
            found.insert((*commit).to_owned());
        }
    }
    Ok(found)
}

fn lines(list: &[&str]) -> Vec<u8> {
    list.iter()
        .flat_map(|l| [l.as_bytes(), b"\n"].concat())
        .collect()
}

async fn set_refs(repo: &str, workspace_id: &str, s: &CodeState) -> Result<()> {
    for (name, oid) in [
        ("worktree", &s.worktree),
        ("head", &s.head),
        ("base", &s.base),
    ] {
        let r = format!("{SAVE_REF_PREFIX}{workspace_id}/{name}");
        let args: Vec<&str> = if oid.is_empty() {
            vec!["update-ref", "-d", &r]
        } else {
            vec!["update-ref", &r, oid]
        };
        ref_git(repo, &args, None).await?;
    }
    Ok(())
}

/// Changes Recur's own refs. A git that was killed leaves its lock, and nothing else ever
/// removes it.
// simplify: not `packed-refs.lock`; a deletion that was killed there has to be cleared by hand.
async fn ref_git(repo: &str, args: &[&str], stdin: Option<Vec<u8>>) -> Result<()> {
    loop {
        let e = match git(repo, &[], args, stdin.clone()).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        let said = e.to_string();
        let lock = said
            .split_once("Unable to create '")
            .and_then(|(_, l)| l.split_once(".lock'"))
            .map(|(l, _)| PathBuf::from(format!("{l}.lock")))
            .filter(|l| l.to_string_lossy().contains("/refs/recur/"));
        let Some(lock) = lock else {
            return Err(e);
        };
        match std::fs::metadata(&lock).and_then(|m| m.modified()) {
            Ok(at) if at.elapsed().is_ok_and(|d| d < LOCKED) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok(_) => std::fs::remove_file(&lock).map_err(|_| e)?,
            Err(_) => {}
        }
    }
}

/// What git is in the middle of in this worktree.
pub async fn in_progress(worktree: &str) -> Result<Option<&'static str>> {
    let dir = text(worktree, &["rev-parse", "--absolute-git-dir"]).await?;
    let dir = Path::new(&dir);
    for (file, what) in [
        ("rebase-merge", "a rebase"),
        ("rebase-apply", "a rebase"),
        ("MERGE_HEAD", "a merge"),
        ("CHERRY_PICK_HEAD", "a cherry-pick"),
        ("REVERT_HEAD", "a revert"),
        ("BISECT_LOG", "a bisect"),
        ("sequencer", "a cherry-pick or revert"),
    ] {
        if dir.join(file).exists() {
            return Ok(Some(what));
        }
    }
    let unmerged = git(worktree, &[], &["ls-files", "-u", "-z"], None).await?;
    Ok((!unmerged.is_empty()).then_some("a conflict"))
}

async fn head_of(worktree: &str) -> (String, String) {
    (
        rev(worktree, "HEAD").await.unwrap_or_default(),
        text(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await
            .unwrap_or_default(),
    )
}

async fn capture_once(
    worktree: &str,
    scratch: &Path,
    base: &str,
    max_file: u64,
) -> Result<(CodeState, Vec<Skipped>)> {
    let (head, branch) = head_of(worktree).await;
    let object_format = text(worktree, &["rev-parse", "--show-object-format"]).await?;
    let mut state = CodeState {
        object_format,
        branch,
        head,
        base: base_tip(worktree, base).await,
        upstream: text(
            worktree,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
        )
        .await
        .unwrap_or_default(),
        ..CodeState::default()
    };

    let top = Path::new(worktree);
    let status = status(worktree).await?;
    let mut skipped = Vec::new();
    let mut exclude: Vec<Vec<u8>> = Vec::new();
    let mut unstage: Vec<u8> = Vec::new();
    let mut filter_check: Vec<Vec<u8>> = Vec::new();
    let mut skip = |path: &[u8], reason: String| {
        skipped.push(Skipped {
            path: String::from_utf8_lossy(path).into_owned(),
            reason,
        })
    };
    for e in &status {
        if e.submodule {
            skip(&e.path, "a submodule with changes of its own".into());
            continue;
        }
        if e.untracked && e.path.ends_with(b"/") {
            let path = e.path[..e.path.len() - 1].to_vec();
            skip(&path, "a git repository inside the workspace".into());
            exclude.push(path);
            continue;
        }
        if secret_path(&e.path) {
            skip(&e.path, "may hold credentials".into());
            exclude.push(e.path.clone());
            if e.xy[0] != b'.' && !e.untracked {
                unstage.extend_from_slice(&e.head_entry);
            }
            continue;
        }
        let size = match std::fs::symlink_metadata(top.join(OsStr::from_bytes(&e.path))) {
            Ok(m) if m.is_file() => m.len(),
            _ => continue,
        };
        if (e.untracked || e.xy[1] != b'.') && size > max_file {
            skip(&e.path, format!("larger than {} MB", max_file >> 20));
            exclude.push(e.path.clone());
            continue;
        }
        filter_check.push(e.path.clone());
    }
    let (assume, skip_wt) = flagged(worktree).await?;
    let mut clear_assume = Vec::new();
    let mut clear_skip = Vec::new();
    for (list, clear) in [(&assume, &mut clear_assume), (&skip_wt, &mut clear_skip)] {
        for p in list {
            let on_disk = std::fs::symlink_metadata(top.join(OsStr::from_bytes(p)));
            let Ok(m) = on_disk else { continue };
            if secret_path(p) || (m.is_file() && m.len() > max_file) {
                continue;
            }
            clear.extend_from_slice(p);
            clear.push(0);
            filter_check.push(p.clone());
        }
    }
    state.flags.assume_unchanged = assume;
    // A sparse checkout's absent files are whole at the destination.
    state.flags.skip_worktree = skip_wt
        .into_iter()
        .filter(|p| std::fs::symlink_metadata(top.join(OsStr::from_bytes(p))).is_ok())
        .collect();
    for (p, filter) in filtered(worktree, &filter_check).await? {
        if filter == "lfs" {
            skip(&p, "Git LFS content that is not committed".into());
            exclude.push(p);
        } else if filter_changes(worktree, &p).await? {
            skip(&p, format!("the git filter {filter} keeps only some of it"));
        }
    }
    for p in lfs_paths(worktree, &unpushed_paths(worktree, &state.head).await).await? {
        skip(&p, "Git LFS content that is not pushed".into());
    }

    // The index as it is staged, without credentials.
    let index = scratch.join("index");
    copy_index(worktree, &index).await?;
    let env = index_env(&index);
    if !unstage.is_empty() {
        git(
            worktree,
            &env,
            &["update-index", "-z", "--index-info"],
            Some(unstage),
        )
        .await?;
    }
    let tree = text_env(worktree, &env, &["write-tree"]).await?;
    state.index = commit(worktree, &tree, &state.head, "recur save: index").await?;
    // The entries a tree does not have. One whose file is gone says nothing.
    let intended = [
        "diff-index",
        "--cached",
        "--ita-visible-in-index",
        "--name-only",
        "-z",
        &tree,
    ];
    state.flags.intent_to_add = git(worktree, &env, &intended, None)
        .await?
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty() && !exclude.iter().any(|e| e == p))
        .filter(|p| std::fs::symlink_metadata(top.join(OsStr::from_bytes(p))).is_ok())
        .map(<[u8]>::to_vec)
        .collect();

    // The working tree on it.
    for (bit, list) in [
        ("--no-assume-unchanged", clear_assume),
        ("--no-skip-worktree", clear_skip),
    ] {
        if !list.is_empty() {
            git(
                worktree,
                &env,
                &["update-index", bit, "-z", "--stdin"],
                Some(list),
            )
            .await?;
        }
    }
    let mut pathspec = b":(top)\0".to_vec();
    for p in &exclude {
        pathspec.extend_from_slice(b":(top,exclude,literal)");
        pathspec.extend_from_slice(p);
        pathspec.push(0);
    }
    let mut add = vec!["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"];
    if text(worktree, &["config", "--bool", "core.sparseCheckout"])
        .await
        .is_ok_and(|v| v == "true")
    {
        add.push("--sparse");
    }
    git(worktree, &env, &add, Some(pathspec)).await?;
    let tree = text_env(worktree, &env, &["write-tree"]).await?;
    state.worktree = commit(worktree, &tree, &state.index, "recur save: worktree").await?;
    let _ = std::fs::remove_file(&index);
    Ok((state, skipped))
}

struct Entry {
    path: Vec<u8>,
    xy: [u8; 2],
    untracked: bool,
    submodule: bool,
    /// An `update-index --index-info` record that puts HEAD's entry back.
    head_entry: Vec<u8>,
}

async fn status(worktree: &str) -> Result<Vec<Entry>> {
    let out = git(
        worktree,
        &[],
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        None,
    )
    .await?;
    let mut list = Vec::new();
    for rec in out.split(|b| *b == 0) {
        match rec.first() {
            Some(b'?') if rec.len() > 2 => list.push(Entry {
                path: rec[2..].to_vec(),
                xy: *b"??",
                untracked: true,
                submodule: false,
                head_entry: Vec::new(),
            }),
            // 1 XY sub mH mI mW hH hI path
            Some(b'1') => {
                let f: Vec<&[u8]> = rec.splitn(9, |b| *b == b' ').collect();
                let [_, xy, sub, mode, _, _, oid, _, path] = f[..] else {
                    return Err(Error::msg("git status: unexpected output"));
                };
                let gone = mode == b"000000";
                let mut head_entry = Vec::new();
                head_entry.extend_from_slice(if gone { b"0" } else { mode });
                head_entry.push(b' ');
                head_entry.extend_from_slice(oid);
                head_entry.push(b'\t');
                head_entry.extend_from_slice(path);
                head_entry.push(0);
                list.push(Entry {
                    path: path.to_vec(),
                    xy: [xy[0], xy[1]],
                    untracked: false,
                    submodule: sub.first() == Some(&b'S') && sub != b"S...",
                    head_entry,
                });
            }
            Some(b'u') => return Err(Error::msg("a conflict is in progress")),
            _ => {}
        }
    }
    Ok(list)
}

/// The assume-unchanged and the skip-worktree paths.
async fn flagged(worktree: &str) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let out = git(worktree, &[], &["ls-files", "-v", "-z"], None).await?;
    let (mut assume, mut skip) = (Vec::new(), Vec::new());
    for rec in out.split(|b| *b == 0).filter(|r| r.len() > 2) {
        if rec[0].is_ascii_lowercase() {
            assume.push(rec[2..].to_vec());
        }
        if rec[0].eq_ignore_ascii_case(&b'S') {
            skip.push(rec[2..].to_vec());
        }
    }
    Ok((assume, skip))
}

/// The paths that have a filter, with its name.
async fn filtered(worktree: &str, paths: &[Vec<u8>]) -> Result<Vec<(Vec<u8>, String)>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let out = git(
        worktree,
        &[],
        &["check-attr", "-z", "--stdin", "filter"],
        Some(nul_list(paths)),
    )
    .await?;
    let f: Vec<&[u8]> = out.split(|b| *b == 0).collect();
    Ok(f.chunks(3)
        .filter(|c| c.len() == 3 && !matches!(c[2], b"unspecified" | b"unset" | b"set"))
        .map(|c| (c[0].to_vec(), String::from_utf8_lossy(c[2]).into_owned()))
        .collect())
}

/// The paths whose filter is Git LFS.
async fn lfs_paths(worktree: &str, paths: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
    let all = filtered(worktree, paths).await?;
    Ok(all
        .into_iter()
        .filter(|(_, f)| f == "lfs")
        .map(|(p, _)| p)
        .collect())
}

/// Whether what git keeps of a file is not all of it.
async fn filter_changes(worktree: &str, path: &[u8]) -> Result<bool> {
    let path = OsStr::from_bytes(path);
    if !std::fs::symlink_metadata(Path::new(worktree).join(path)).is_ok_and(|m| m.is_file()) {
        return Ok(false);
    }
    let hash = async |more: &[&str]| {
        let mut args: Vec<&OsStr> = ["-C", worktree, "hash-object"].map(OsStr::new).to_vec();
        args.extend(more.iter().map(OsStr::new));
        args.extend([OsStr::new("--"), path]);
        let ran = command(args).capture().await;
        ran.result.map(|()| ran.stdout)
    };
    Ok(hash(&[]).await? != hash(&["--no-filters"]).await?)
}

/// Paths changed by commits no remote has. Empty without a remote, where nothing is ever pushed.
async fn unpushed_paths(worktree: &str, head: &str) -> Vec<Vec<u8>> {
    if head.is_empty()
        || text(worktree, &["remote"])
            .await
            .is_ok_and(|r| r.is_empty())
    {
        return Vec::new();
    }
    let out = git(
        worktree,
        &[],
        &[
            "log",
            "-z",
            "--format=",
            "--name-only",
            head,
            "--not",
            "--remotes",
        ],
        None,
    )
    .await
    .unwrap_or_default();
    let set: HashSet<&[u8]> = out
        .split(|b| *b == 0)
        .map(|p| p.strip_prefix(b"\n").unwrap_or(p))
        .filter(|p| !p.is_empty())
        .collect();
    set.into_iter().map(<[u8]>::to_vec).collect()
}

async fn copy_index(worktree: &str, to: &Path) -> Result<()> {
    let real = text(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )
    .await?;
    let _ = std::fs::remove_file(to);
    match std::fs::copy(&real, to) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io_path(&real, &e)),
    }
}

async fn commit(repo: &str, tree: &str, parent: &str, msg: &str) -> Result<String> {
    let mut args = vec!["commit-tree", tree, "-m", msg];
    if !parent.is_empty() {
        args.extend(["-p", parent]);
    }
    text_env(repo, &IDENTITY, &args).await
}

/// The tip of a base branch: the local one, else what the name resolves to.
async fn base_tip(repo: &str, base: &str) -> String {
    if base.is_empty() {
        return String::new();
    }
    for r in [
        format!("refs/heads/{base}"),
        base.to_owned(),
        format!("refs/remotes/origin/{base}"),
    ] {
        if let Some(oid) = rev(repo, &r).await {
            return oid;
        }
    }
    String::new()
}

/// Which of `oids` this repository has as commits.
pub async fn existing_commits(repo: &str, oids: &[String]) -> Result<Vec<String>> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = oids.join("\n");
    input.push('\n');
    let out = git(
        repo,
        &[],
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(input.into_bytes()),
    )
    .await?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.strip_suffix(" commit"))
        .map(str::to_owned)
        .collect())
}

/// Commits a bundle may leave out for this repository: the tips of its branches, remote branches
/// and saves.
pub async fn known_tips(repo: &str) -> Result<Vec<String>> {
    let out = text(
        repo,
        &[
            "for-each-ref",
            "--format=%(objectname) %(objecttype)",
            "refs/heads",
            "refs/remotes",
            SAVE_REF_PREFIX.trim_end_matches('/'),
        ],
    )
    .await?;
    let set: HashSet<&str> = out
        .lines()
        .filter_map(|l| l.strip_suffix(" commit"))
        .collect();
    let mut list: Vec<String> = set.into_iter().map(str::to_owned).collect();
    list.sort();
    Ok(list)
}

/// Writes what `refs` reach and `have` does not into a bundle. False when there is nothing.
pub async fn bundle(repo: &str, refs: &[String], have: &[String], out: &Path) -> Result<bool> {
    let have = existing_commits(repo, have).await?;
    let mut revs = refs.join("\n");
    for h in &have {
        revs.push_str("\n^");
        revs.push_str(h);
    }
    revs.push('\n');
    let count = git(
        repo,
        &[],
        &["rev-list", "-n", "1", "--stdin"],
        Some(revs.clone().into_bytes()),
    )
    .await?;
    if count.is_empty() {
        return Ok(false);
    }
    refuse_shallow(repo, &revs).await?;
    let path = out.to_string_lossy().into_owned();
    let made = git(
        repo,
        &[],
        &["bundle", "create", "--quiet", &path, "--stdin"],
        Some(revs.into_bytes()),
    )
    .await;
    if made.is_err() {
        let _ = std::fs::remove_file(out);
    }
    made.map(|_| true)
}

/// A shallow clone lacks the parents of its boundary commits, so nothing that reaches one can be
/// given away.
async fn refuse_shallow(repo: &str, revs: &str) -> Result<()> {
    let file = text(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "shallow",
        ],
    )
    .await?;
    let Ok(shallow) = std::fs::read_to_string(&file) else {
        return Ok(());
    };
    let edge: HashSet<&str> = shallow.lines().collect();
    let out = git(
        repo,
        &[],
        &["rev-list", "--stdin"],
        Some(revs.as_bytes().to_vec()),
    )
    .await?;
    if String::from_utf8_lossy(&out)
        .lines()
        .any(|c| edge.contains(c))
    {
        return Err(Error::msg(
            "this is a shallow clone: run \"git fetch --unshallow\" first",
        ));
    }
    Ok(())
}

/// Adds a bundle's objects. Fails when a commit it builds on is missing here.
pub async fn unbundle(repo: &str, file: &Path) -> Result<()> {
    git(
        repo,
        &[],
        &["bundle", "unbundle", &file.to_string_lossy()],
        None,
    )
    .await
    .map(drop)
}

/// Says what of everything `tips` reach is not here.
pub async fn complete(repo: &str, tips: &[String]) -> Result<()> {
    let mut revs: String = tips.join("\n");
    // What a branch or an earlier save reaches is whole already.
    revs.push_str("\n--not\n--branches\n--remotes\n--glob=refs/recur/saves/\n");
    git(
        repo,
        &[],
        &["rev-list", "--objects", "--quiet", "--stdin"],
        Some(revs.into_bytes()),
    )
    .await
    .map(drop)
}

/// Has `name` be at `tip`, where that takes nothing from anybody: forward only, and not what is
/// checked out. A checkout that is `ours`, which this host made itself, may also go elsewhere, and
/// follows when it has no changes. A remote's branch that is further already stays.
pub async fn move_branch(repo: &str, name: &str, tip: &str, ours: bool) -> Result<()> {
    let at = text(repo, &["rev-parse", "-q", "--verify", name]).await;
    let Ok(old) = at.map(|o| o.trim().to_owned()) else {
        let none = "0".repeat(tip.len());
        let made = ["update-ref", name, tip, &none];
        return git(repo, &[], &made, None).await.map(drop);
    };
    if old == tip {
        return Ok(());
    }
    if name.starts_with("refs/remotes/") {
        let past = ["merge-base", "--is-ancestor", tip, &old];
        if git(repo, &[], &past, None).await.is_ok() {
            return Ok(());
        }
    }
    let branch = name.strip_prefix("refs/heads/").unwrap_or(name);
    let head = text(repo, &["symbolic-ref", "-q", "HEAD"]).await;
    let follows = head.is_ok_and(|h| h.trim() == name);
    let trees = text(repo, &["worktree", "list", "--porcelain"]).await?;
    let is = format!("branch {name}");
    let trees = trees.lines().filter(|l| *l == is).count();
    if trees > usize::from(follows) || follows && !ours {
        let e = format!("{branch} is checked out there and is not moved");
        return Err(Error::msg(e));
    }
    let forward = ["merge-base", "--is-ancestor", &old, tip];
    if !ours && git(repo, &[], &forward, None).await.is_err() {
        let e = format!("{branch} has commits there that are not in what would replace them");
        return Err(Error::msg(e));
    }
    let changes = ["status", "--porcelain", "--untracked-files=no"];
    if follows && !text(repo, &changes).await?.is_empty() {
        return Err(Error::msg(format!("{branch} has changes there")));
    }
    git(repo, &[], &["update-ref", name, tip, &old], None).await?;
    if follows {
        git(repo, &[], &["reset", "-q", "--hard", tip], None).await?;
    }
    Ok(())
}

pub async fn set_ref(repo: &str, name: &str, oid: &str) -> Result<()> {
    ref_git(repo, &["update-ref", name, oid], None).await
}

/// ref → oid below `prefix`.
pub async fn refs_below(repo: &str, prefix: &str) -> Result<Vec<(String, String)>> {
    let out = text(
        repo,
        &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
    )
    .await?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(r, o)| (r.to_owned(), o.to_owned()))
        .collect())
}

/// Sets and deletes refs in one transaction: an empty oid deletes.
pub async fn update_refs(repo: &str, refs: &[(String, String)]) -> Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    let mut input = String::new();
    for (r, oid) in refs {
        if oid.is_empty() {
            input.push_str(&format!("delete {r}\n"));
        } else {
            input.push_str(&format!("update {r} {oid}\n"));
        }
    }
    ref_git(repo, &["update-ref", "--stdin"], Some(input.into_bytes())).await
}

pub async fn init_bare(dir: &Path, object_format: &str) -> Result<()> {
    private_dir(dir)?;
    let format = format!("--object-format={object_format}");
    git(
        &dir.to_string_lossy(),
        &[],
        &["init", "--quiet", "--bare", &format, "."],
        None,
    )
    .await
    .map(drop)
}

/// Drops what no ref of a bare repository reaches.
pub async fn gc(repo: &str) -> Result<()> {
    git(repo, &[], &["gc", "--quiet", "--prune=now"], None)
        .await
        .map(drop)
}

/// Where [`restore`] puts a code state whose objects are already in `repo`.
pub struct Restore<'a> {
    pub repo: &'a str,
    pub worktree: &'a str,
    pub workspace_id: &'a str,
    pub base_branch: &'a str,
    pub state: &'a CodeState,
}

/// What a first [`restore`] changed in the repository besides the worktree, to undo it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restored {
    /// The branch was made here.
    pub created_branch: bool,
    /// The branch's tip before, when it was moved.
    pub moved_from: String,
    /// The base branch was made here.
    pub created_base: bool,
}

/// [`restore`] with the configuration of the repository alone: no user's or system's, and so none of the
/// filters, which run commands, that a save could name.
pub async fn restore_plain(r: Restore<'_>) -> Result<Restored> {
    for tree in [&r.state.worktree, &r.state.index, &r.state.head] {
        let looked = tokio::time::timeout(VIEW_LOOK, refuse_huge(r.repo, tree)).await;
        looked.unwrap_or_else(|_| Err(Error::msg("there is too much code in it")))?;
    }
    PLAIN.scope((), restore(r)).await
}

/// What is laid out to be looked at.
const VIEW_FILES: u64 = if cfg!(test) { 5_000 } else { 1_000_000 };
const VIEW_BYTES: u64 = 8 << 30;
const VIEW_LOOK: Duration = Duration::from_secs(60);

/// A tree is named as often as another likes: a few of them are more files than a disk has.
async fn refuse_huge(repo: &str, tree: &str) -> Result<()> {
    if tree.is_empty() {
        return Ok(());
    }
    let list = ["-C", repo, "ls-tree", "-r", "-l", "-z", tree];
    let mut running = command(list).spawn_stdout()?;
    let Some(out) = running.stdout.take() else {
        return Ok(());
    };
    let (mut files, mut bytes) = (0, 0u64);
    let mut records = tokio::io::BufReader::new(out).split(0);
    while let Some(rec) = records.next_segment().await? {
        let size = String::from_utf8_lossy(&rec);
        let size = size.split_whitespace().nth(3).and_then(|s| s.parse().ok());
        files += 1;
        bytes = bytes.saturating_add(size.unwrap_or(0));
        if files > VIEW_FILES || bytes > VIEW_BYTES {
            running.kill().await;
            return Err(Error::msg("there is too much code in it"));
        }
    }
    running.wait().await
}

tokio::task_local! {
    static PLAIN: ();
}

/// Makes `worktree` the saved state: the branch, the index and the files. Creates it when it is
/// missing, and otherwise changes only what differs; ignored and untracked files stay. One that
/// fails leaves no branch or worktree that was not there.
pub async fn restore(r: Restore<'_>) -> Result<Restored> {
    let (mut done, mut made) = (Restored::default(), false);
    match restore_into(&r, &mut done, &mut made).await {
        Ok(()) => Ok(done),
        Err(e) => {
            if made {
                unrestore(r.repo, r.worktree, r.state, r.base_branch, &done).await;
            }
            Err(e)
        }
    }
}

async fn restore_into(r: &Restore<'_>, done: &mut Restored, made: &mut bool) -> Result<()> {
    let s = r.state;
    let exists = Path::new(r.worktree).join(".git").exists();
    if text(r.repo, &["rev-parse", "--show-object-format"]).await? != s.object_format {
        return Err(Error::msg(format!(
            "the repository here does not use {} objects",
            s.object_format
        )));
    }
    refuse_case_collisions(r.repo, &s.worktree).await?;
    if !exists {
        let left = rev(r.repo, &left_ref(r.workspace_id))
            .await
            .unwrap_or_default();
        branch_free(r.repo, &s.branch, &s.head, &left, done).await?;
        let _serial = crate::worktree::add_lock(r.repo).lock_owned().await;
        if let Some(parent) = Path::new(r.worktree).parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::io_path(&parent.to_string_lossy(), &e))?;
        }
        let _ = git(r.repo, &[], &["worktree", "prune"], None).await;
        if s.head.is_empty() {
            let mut add = vec!["worktree", "add", "--quiet", "--orphan"];
            if !s.branch.is_empty() {
                add.extend(["-b", &s.branch]);
            }
            add.push(r.worktree);
            git(r.repo, &[], &add, None).await?;
        } else {
            git(
                r.repo,
                &[],
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "--no-checkout",
                    "--detach",
                    r.worktree,
                    &s.head,
                ],
                None,
            )
            .await?;
        }
        *made = true;
    }
    set_refs(r.repo, r.workspace_id, s).await?;
    if !s.base.is_empty()
        && !r.base_branch.is_empty()
        && base_tip(r.repo, r.base_branch).await.is_empty()
    {
        git(
            r.repo,
            &[],
            &["branch", "--no-track", r.base_branch, &s.base],
            None,
        )
        .await?;
        done.created_base = true;
    }
    let msg = ["-m", "recur: moved here"];
    if !s.head.is_empty() && !s.branch.is_empty() {
        let name = format!("refs/heads/{}", s.branch);
        let mut args = vec!["update-ref"];
        args.extend(msg);
        args.extend([name.as_str(), s.head.as_str()]);
        git(r.repo, &[], &args, None).await?;
        git(
            r.worktree,
            &[],
            &["symbolic-ref", msg[0], msg[1], "HEAD", &name],
            None,
        )
        .await?;
    } else if !s.head.is_empty() {
        git(
            r.worktree,
            &[],
            &["update-ref", "--no-deref", msg[0], msg[1], "HEAD", &s.head],
            None,
        )
        .await?;
    }
    if !s.upstream.is_empty() && !s.branch.is_empty() {
        let to = format!("--set-upstream-to={}", s.upstream);
        let _ = git(r.worktree, &[], &["branch", "--quiet", &to], None).await;
    }

    let git_dir = PathBuf::from(text(r.worktree, &["rev-parse", "--absolute-git-dir"]).await?);
    // The files as this restore's predecessor left them, so that a later one removes what went
    // away meanwhile.
    let files = git_dir.join("recur-restore-index");
    let env = index_env(&files);
    let read = [
        "-c",
        "core.sparseCheckout=false",
        "read-tree",
        "--reset",
        "-u",
        &s.worktree,
    ];
    let mut lfs = env.clone();
    lfs.push(("GIT_LFS_SKIP_SMUDGE", "1"));
    git(r.worktree, &lfs, &read, None).await?;
    if text_env(r.worktree, &env, &["write-tree"]).await?
        != text(
            r.worktree,
            &["rev-parse", &format!("{}^{{tree}}", s.worktree)],
        )
        .await?
    {
        return Err(Error::msg("the files did not arrive whole"));
    }
    refuse_lost_files(r.repo, r.worktree, &s.worktree).await?;
    // One tree without -u takes the stat data of entries that are the same.
    let index = git_dir.join("recur-new-index");
    let copied = std::fs::copy(&files, &index);
    copied.map_err(|e| Error::io_path(&files.to_string_lossy(), &e))?;
    let env = index_env(&index);
    git(r.worktree, &env, &["read-tree", "-m", &s.index], None).await?;
    if !s.flags.intent_to_add.is_empty() {
        git(
            r.worktree,
            &env,
            &[
                "--literal-pathspecs",
                "add",
                "-N",
                "-f",
                "--ignore-errors",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            Some(nul_list(&s.flags.intent_to_add)),
        )
        .await?;
    }
    for (bit, list) in [
        ("--assume-unchanged", &s.flags.assume_unchanged),
        ("--skip-worktree", &s.flags.skip_worktree),
    ] {
        if !list.is_empty() {
            let args = ["update-index", bit, "-z", "--stdin"];
            git(r.worktree, &env, &args, Some(nul_list(list))).await?;
        }
    }
    std::fs::rename(&index, git_dir.join("index"))
        .map_err(|e| Error::io_path(&index.to_string_lossy(), &e))
}

/// Where a workspace that left this repository left its branch.
fn left_ref(workspace_id: &str) -> String {
    format!("{SAVE_REF_PREFIX}{workspace_id}/left")
}

/// Remembers where the workspace leaves its branch: it may come back with another history.
pub async fn note_left(worktree: &str, workspace_id: &str) -> Result<()> {
    match rev(worktree, "HEAD").await {
        Some(head) => set_ref(worktree, &left_ref(workspace_id), &head).await,
        None => Ok(()),
    }
}

/// Whether `worktree` is where a workspace that left this repository was, as it left it.
pub async fn is_left(repo: &str, worktree: &str, workspace_id: &str) -> bool {
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    rev(worktree, "HEAD").await.is_some()
        && rev(worktree, "HEAD").await == rev(repo, &left_ref(workspace_id)).await
        && text(worktree, &common).await.ok() == text(repo, &common).await.ok()
}

/// Whether the saved branch may be set here: it is free, behind the saved tip, or where the
/// workspace left it.
async fn branch_free(
    repo: &str,
    branch: &str,
    head: &str,
    left: &str,
    done: &mut Restored,
) -> Result<()> {
    if branch.is_empty() {
        return Ok(());
    }
    let name = format!("refs/heads/{branch}");
    let Some(tip) = rev(repo, &name).await else {
        done.created_branch = true;
        return Ok(());
    };
    let out = text(repo, &["worktree", "list", "--porcelain"]).await?;
    let mut at = "";
    for l in out.lines() {
        if let Some(p) = l.strip_prefix("worktree ") {
            at = p;
        } else if l.strip_prefix("branch ") == Some(name.as_str()) {
            return Err(Error::msg(format!(
                "branch {branch:?} is checked out in {at}"
            )));
        }
    }
    let behind = !head.is_empty()
        && git(
            repo,
            &[],
            &["merge-base", "--is-ancestor", &tip, head],
            None,
        )
        .await
        .is_ok();
    if !behind && tip != left {
        return Err(Error::msg(format!(
            "branch {branch:?} has commits here that the workspace does not have: rename or delete it first"
        )));
    }
    done.moved_from = tip;
    Ok(())
}

/// Undoes a [`restore`] whose workspace is not wanted after all.
pub async fn unrestore(repo: &str, worktree: &str, s: &CodeState, base: &str, done: &Restored) {
    let _ = git(
        repo,
        &[],
        &["worktree", "remove", "--force", worktree],
        None,
    )
    .await;
    let _ = std::fs::remove_dir_all(worktree);
    let _ = git(repo, &[], &["worktree", "prune"], None).await;
    if !s.branch.is_empty() && (done.created_branch || !done.moved_from.is_empty()) {
        let name = format!("refs/heads/{}", s.branch);
        let args: Vec<&str> = if done.created_branch {
            vec!["update-ref", "-d", &name, &s.head]
        } else {
            vec!["update-ref", &name, &done.moved_from, &s.head]
        };
        let _ = git(repo, &[], &args, None).await;
    }
    if done.created_base && !base.is_empty() {
        let name = format!("refs/heads/{base}");
        let _ = git(repo, &[], &["update-ref", "-d", &name, &s.base], None).await;
    }
}

/// On a file system that ignores case, two files may be one. Git says so when it made the
/// repository; what it did not say is found by [`refuse_lost_files`].
async fn refuse_case_collisions(repo: &str, tree: &str) -> Result<()> {
    if text(repo, &["config", "--bool", "core.ignoreCase"])
        .await
        .map_or(true, |v| v != "true")
    {
        return Ok(());
    }
    let out = git(
        repo,
        &[],
        &["ls-tree", "-r", "-z", "--name-only", tree],
        None,
    )
    .await?;
    let mut seen = HashSet::new();
    for p in out.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let p = String::from_utf8_lossy(p);
        if !seen.insert(p.to_lowercase()) {
            return Err(Error::msg(format!(
                "{p:?} has another file here that differs only in case"
            )));
        }
    }
    Ok(())
}

/// Two names that are one here (by case, by Unicode normalization) leave one file, and git says
/// nothing.
async fn refuse_lost_files(repo: &str, worktree: &str, tree: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let out = git(repo, &[], &["ls-tree", "-r", "-z", tree], None).await?;
    let mut seen = HashSet::new();
    for rec in out.split(|b| *b == 0) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        if rec.starts_with(b"160000") {
            continue;
        }
        let path = &rec[tab + 1..];
        let on_disk = std::fs::symlink_metadata(Path::new(worktree).join(OsStr::from_bytes(path)));
        if !on_disk.is_ok_and(|m| !m.is_dir() && seen.insert((m.dev(), m.ino()))) {
            return Err(Error::msg(format!(
                "{:?} has the same name here as another file",
                String::from_utf8_lossy(path)
            )));
        }
    }
    Ok(())
}

async fn rev(repo: &str, r: &str) -> Option<String> {
    text(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{r}^{{commit}}"),
        ],
    )
    .await
    .ok()
    .filter(|s| !s.is_empty())
}

fn nul_list(paths: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in paths {
        out.extend_from_slice(p);
        out.push(0);
    }
    out
}

fn index_env(index: &Path) -> Vec<(&'static str, &str)> {
    vec![("GIT_INDEX_FILE", index.to_str().unwrap_or_default())]
}

fn private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::io_path(&dir.to_string_lossy(), &e))
}

async fn text(dir: &str, args: &[&str]) -> Result<String> {
    text_env(dir, &[], args).await
}

async fn text_env(dir: &str, env: &[(&str, &str)], args: &[&str]) -> Result<String> {
    git(dir, env, args, None)
        .await
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
}

async fn git(
    dir: &str,
    env: &[(&str, &str)],
    args: &[&str],
    stdin: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    let mut cmd = command(["-C", dir]).args(QUIET).args(args);
    if PLAIN.try_with(|()| ()).is_ok() {
        cmd = cmd
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    for (k, v) in env {
        cmd = cmd.env(k, v);
    }
    if let Some(i) = stdin {
        cmd = cmd.stdin(i);
    }
    let ran = cmd.capture().await;
    match ran.result {
        Ok(()) => Ok(ran.stdout),
        Err(e) => {
            let verb = args
                .iter()
                .find(|a| !a.starts_with('-') && !a.contains('='))
                .copied()
                .unwrap_or_default();
            let msg = String::from_utf8_lossy(&ran.stderr).trim().to_owned();
            Err(if msg.is_empty() {
                e.wrap(format!("git {verb}"))
            } else {
                e.wrap(format!("git {verb}: {msg}"))
            })
        }
    }
}

#[cfg(test)]
mod tests;
