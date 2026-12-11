use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command as Proc, Stdio};

use super::*;
use crate::testutil::{Dir, git, git_out, init_repo, temp_dir, write};

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn git_bytes(dir: &str, args: &[&str]) -> Vec<u8> {
    let out = Proc::new("git")
        .args(args)
        .current_dir(dir)
        .stderr(Stdio::null())
        .output()
        .expect("git");
    out.stdout
}

/// Every file that is not ignored: kind, mode, bytes.
fn files(dir: &str) -> BTreeMap<Vec<u8>, (u8, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let list = git_bytes(
        dir,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    );
    for p in list.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let full = Path::new(dir).join(OsStr::from_bytes(p));
        let Ok(m) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        let v = if m.is_symlink() {
            (
                b'l',
                std::fs::read_link(&full)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec(),
            )
        } else if m.is_dir() {
            (b'd', Vec::new())
        } else if m.permissions().mode() & 0o111 != 0 {
            (b'x', std::fs::read(&full).unwrap())
        } else {
            (b'f', std::fs::read(&full).unwrap())
        };
        out.insert(p.to_vec(), v);
    }
    out
}

/// Everything git says about a worktree, with the files.
fn picture(dir: &str) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for args in [
        &["status", "--porcelain=v2", "-z", "--untracked-files=all"][..],
        &["diff", "--cached", "--binary", "--no-color"],
        &["diff", "--binary", "--no-color"],
        &["diff", "--cached", "--raw", "-z"],
        &["ls-files", "-s", "-z"],
        &["ls-files", "-v", "-z"],
        &["rev-parse", "--verify", "-q", "HEAD"],
        &["symbolic-ref", "-q", "HEAD"],
        &["log", "--format=%H %s"],
    ] {
        out.push((args.join(" "), git_bytes(dir, args)));
    }
    out
}

fn assert_same(src: &str, dst: &str, what: &str) {
    for (a, b) in picture(src).into_iter().zip(picture(dst)) {
        assert_eq!(
            String::from_utf8_lossy(&a.1),
            String::from_utf8_lossy(&b.1),
            "{what}: git {} (source left)",
            a.0
        );
    }
    assert_eq!(files(src), files(dst), "{what}: files");
}

/// What the source's user can see of their repository.
fn source_state(dir: &str) -> Vec<Vec<u8>> {
    let index = std::fs::read(
        String::from_utf8(git_bytes(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        ))
        .unwrap()
        .trim(),
    )
    .unwrap_or_default();
    vec![
        index,
        git_bytes(dir, &["stash", "list"]),
        git_bytes(dir, &["reflog", "--all"]),
        git_bytes(
            dir,
            &["for-each-ref", "refs/heads", "refs/tags", "refs/remotes"],
        ),
        git_bytes(dir, &["status", "--porcelain=v2", "-z"]),
    ]
}

/// A repository with a worktree on `recur/work`, beside another at the same base.
struct Pair {
    src: Dir,
    dst: Dir,
    _scratch: Dir,
    scratch: PathBuf,
    work: String,
    landed: String,
    round: usize,
}

impl Pair {
    fn new() -> Self {
        let src = init_repo();
        let dst = temp_dir();
        git_out(&dst.path, &["clone", "-q", &src.path, "."]);
        let scratch = temp_dir();
        let work = format!("{}/work", scratch.path);
        git(
            &src.path,
            &["worktree", "add", "-q", "-b", "recur/work", &work],
        );
        Self {
            work,
            landed: format!("{}/landed", scratch.path),
            scratch: PathBuf::from(&scratch.path),
            src,
            dst,
            _scratch: scratch,
            round: 0,
        }
    }

    async fn take(&self) -> Result<(CodeState, Vec<Skipped>)> {
        capture(
            &self.work,
            &self.scratch.join("idx"),
            "p.work",
            "main",
            1 << 20,
        )
        .await
    }

    async fn send(&mut self) -> Result<(CodeState, Vec<Skipped>)> {
        let (s, skipped) = self.take().await?;
        self.round += 1;
        let file = self.scratch.join(format!("b{}", self.round));
        let have = known_tips(&self.dst.path).await?;
        let refs = vec![
            format!("{SAVE_REF_PREFIX}p.work/worktree"),
            format!("{SAVE_REF_PREFIX}p.work/base"),
        ];
        if bundle(&self.src.path, &refs, &have, &file).await? {
            unbundle(&self.dst.path, &file).await?;
        }
        restore(Restore {
            repo: &self.dst.path,
            worktree: &self.landed,
            workspace_id: "p.work",
            base_branch: "main",
            state: &s,
        })
        .await?;
        Ok((s, skipped))
    }
}

const NAMES: [&str; 14] = [
    "a.txt",
    "b.bin",
    "dir/c.txt",
    "dir/deep/d",
    "sp ace.txt",
    "quo\"te",
    "tab\tname",
    "new\nline",
    "ünïcode",
    "-dash",
    ":(glob)x",
    "dir/[brackets]*",
    "#hash",
    "bs\\lash",
];

fn mutate(dir: &str, rng: &mut Rng) {
    let name = NAMES[rng.next(NAMES.len() as u64) as usize];
    let full = Path::new(dir).join(name);
    match rng.next(14) {
        0..=3 => {
            let body: Vec<u8> = (0..rng.next(300)).map(|_| rng.next(256) as u8).collect();
            if full.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                let _ = std::fs::remove_file(&full);
            }
            if let Some(d) = full.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(&full, body);
        }
        4 => {
            let _ = std::fs::remove_file(&full);
        }
        5 => {
            let mode = if rng.next(2) == 0 { 0o755 } else { 0o644 };
            if full.symlink_metadata().is_ok_and(|m| m.is_file()) {
                let _ = std::fs::set_permissions(&full, PermissionsExt::from_mode(mode));
            }
        }
        6 => {
            let _ = std::fs::remove_file(&full);
            let _ = std::os::unix::fs::symlink("a.txt", &full);
        }
        7 | 8 => {
            git_bytes(dir, &["--literal-pathspecs", "add", "-A", "--", name]);
        }
        9 => {
            git_bytes(
                dir,
                &[
                    "--literal-pathspecs",
                    "rm",
                    "-q",
                    "--cached",
                    "-f",
                    "--",
                    name,
                ],
            );
        }
        10 => {
            let to = NAMES[rng.next(NAMES.len() as u64) as usize];
            git_bytes(dir, &["--literal-pathspecs", "mv", "--", name, to]);
        }
        11 => {
            git_bytes(dir, &["--literal-pathspecs", "add", "-N", "--", name]);
        }
        12 => {
            git_bytes(dir, &["add", "-A"]);
        }
        _ => {
            if rng.next(3) == 0 {
                git_bytes(
                    dir,
                    &[
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@e",
                        "commit",
                        "-qam",
                        "c",
                    ],
                );
            }
        }
    }
}

/// An intent to add has no content: one whose file is gone is not kept, and its mode is the
/// file's as it is.
fn settle_intents(dir: &str) {
    let tree = String::from_utf8(git_bytes(dir, &["write-tree"])).unwrap();
    let args = [
        "diff-index",
        "--cached",
        "--ita-visible-in-index",
        "--name-only",
        "-z",
    ];
    let out = git_bytes(dir, &[&args[..], &[tree.trim()]].concat());
    for p in out.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let name = std::str::from_utf8(p).unwrap();
        git(
            dir,
            &[
                "--literal-pathspecs",
                "rm",
                "-q",
                "--cached",
                "-f",
                "--",
                name,
            ],
        );
        if Path::new(dir).join(name).symlink_metadata().is_ok() {
            git(dir, &["--literal-pathspecs", "add", "-N", "--", name]);
        }
    }
}

/// Random worktree states, each sent over the last: the destination is the source byte for byte,
/// and the source does not notice.
#[tokio::test]
async fn random_states_arrive_whole() {
    let seeds = std::env::var("SAVE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2u64);
    let only = std::env::var("SAVE_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    for seed in only.map_or(1..=seeds, |s| s..=s) {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (seed * 7919));
        let mut p = Pair::new();
        write(&p.work, ".gitignore", "ignored/\n*.log\n");
        for step in 0..6 {
            for _ in 0..rng.next(25) {
                mutate(&p.work, &mut rng);
            }
            settle_intents(&p.work);
            write(&p.work, "ignored/cache", "never\n");
            git_bytes(&p.work, &["status"]);
            let before = source_state(&p.work);
            let (s, skipped) = p
                .send()
                .await
                .unwrap_or_else(|e| panic!("{seed}/{step}: {e}"));
            assert_eq!(skipped, [], "{seed}/{step}");
            assert_eq!(
                source_state(&p.work),
                before,
                "{seed}/{step}: source changed"
            );
            assert_same(&p.work, &p.landed, &format!("seed {seed} step {step}"));
            assert!(!Path::new(&p.landed).join("ignored").exists());
            let again = p.take().await.unwrap().0;
            assert_eq!(again, s, "{seed}/{step}: not deterministic");
        }
    }
}

#[tokio::test]
async fn a_lock_that_a_killed_git_left_is_removed() {
    let d = init_repo();
    let repo = d.path.clone();
    let head = git_out(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let lock = |name: &str| {
        let path = Path::new(&repo).join(format!(".git/{name}.lock"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let f = std::fs::File::create(&path).unwrap();
        let then = std::time::SystemTime::now() - 2 * LOCKED;
        f.set_modified(then).unwrap();
        path
    };
    let own = "refs/recur/saves/w/1/base";
    let left = lock(own);
    set_ref(&repo, own, &head).await.unwrap();
    assert!(!left.exists());
    lock(own);
    update_refs(&repo, &[(own.into(), String::new())])
        .await
        .unwrap();
    // What is not Recur's may be somebody's.
    let theirs = lock("refs/heads/theirs");
    assert!(set_ref(&repo, "refs/heads/theirs", &head).await.is_err());
    assert!(theirs.exists());
}

#[tokio::test]
async fn refuses_what_is_in_progress() {
    let p = Pair::new();
    write(&p.work, "README.md", "ours\n");
    git(&p.work, &["commit", "-qam", "ours"]);
    git(&p.work, &["checkout", "-q", "-b", "other", "main"]);
    write(&p.work, "README.md", "theirs\n");
    git(&p.work, &["commit", "-qam", "theirs"]);
    git(&p.work, &["checkout", "-q", "recur/work"]);
    for (start, abort, what) in [
        (
            &["merge", "other"][..],
            &["merge", "--abort"][..],
            "a merge",
        ),
        (&["rebase", "other"], &["rebase", "--abort"], "a rebase"),
        (
            &["cherry-pick", "other"],
            &["cherry-pick", "--abort"],
            "a cherry-pick",
        ),
        (
            &["revert", "--no-commit", "HEAD"],
            &["revert", "--abort"],
            "a revert",
        ),
    ] {
        git_bytes(&p.work, start);
        let e = p.take().await.unwrap_err().to_string();
        assert!(e.contains(what), "{start:?}: {e}");
        git_bytes(&p.work, abort);
        p.take().await.unwrap_or_else(|e| panic!("{abort:?}: {e}"));
    }
}

#[tokio::test]
async fn detached_and_unborn() {
    let mut p = Pair::new();
    git(&p.work, &["checkout", "-q", "--detach"]);
    write(&p.work, "x", "x");
    let (s, _) = p.send().await.unwrap();
    assert_eq!(s.branch, "");
    assert_same(&p.work, &p.landed, "detached");

    let mut p = Pair::new();
    git(&p.work, &["checkout", "-q", "--orphan", "fresh"]);
    write(&p.work, "y", "y");
    let (s, _) = p.send().await.unwrap();
    assert_eq!((s.head.as_str(), s.branch.as_str()), ("", "fresh"));
    assert_same(&p.work, &p.landed, "unborn");
}

#[tokio::test]
async fn index_flags_and_odd_kinds() {
    let mut p = Pair::new();
    for f in ["assumed", "skipped", "plain"] {
        write(&p.work, f, "one\n");
    }
    write(&p.work, "kind", "a file\n");
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "files"]);
    git(&p.work, &["update-index", "--assume-unchanged", "assumed"]);
    git(&p.work, &["update-index", "--skip-worktree", "skipped"]);
    write(&p.work, "assumed", "changed\n");
    write(&p.work, "skipped", "changed\n");
    std::fs::remove_file(format!("{}/kind", p.work)).unwrap();
    write(&p.work, "kind/now-a-dir", "x\n");
    write(&p.work, "intended", "later\n");
    git(&p.work, &["add", "-N", "intended"]);
    let (_, skipped) = p.send().await.unwrap();
    assert_eq!(skipped, []);
    assert_same(&p.work, &p.landed, "flags");
    assert_eq!(
        std::fs::read_to_string(format!("{}/skipped", p.landed)).unwrap(),
        "changed\n"
    );
}

/// Credentials, large files, nested repositories, submodules and LFS content are named, and none
/// of their content is in any object of the save.
#[tokio::test]
async fn leaves_behind_by_name() {
    let mut p = Pair::new();
    write(&p.work, ".gitattributes", "*.psd filter=lfs\n");
    write(&p.work, "conf/.env.local", "committed\n");
    git(&p.work, &["add", "-A", "-f"]);
    git(&p.work, &["commit", "-qm", "attrs"]);
    write(&p.work, ".env", "SECRET=1\n");
    write(&p.work, ".envrc", "export SECRET=1\n");
    write(&p.work, ".env-prod", "SECRET=1\n");
    write(&p.work, "certs/site.pem", "SECRET\n");
    git(&p.work, &["add", "-f", "certs/site.pem"]);
    write(&p.work, "conf/.env.local", "SECRET edit\n");
    git(&p.work, &["add", "-f", "conf/.env.local"]);
    write(&p.work, ".env.example", "fine\n");
    write(&p.work, "art.psd", "pixels\n");
    std::fs::write(format!("{}/big", p.work), vec![7u8; 2 << 20]).unwrap();
    let nested = format!("{}/nested", p.work);
    std::fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    write(&nested, "in", "x");
    git(&nested, &["add", "-A"]);
    git(&nested, &["commit", "-qm", "n"]);
    git(&p.work, &["config", "filter.strip.clean", "grep -v output"]);
    let attrs = "*.psd filter=lfs\n*.ipynb filter=strip\n*.none filter=unknown\n";
    write(&p.work, ".gitattributes", attrs);
    write(&p.work, "a.ipynb", "input\noutput\n");
    write(&p.work, "clean.ipynb", "input\n");
    write(&p.work, "b.none", "as it is\n");
    let before = source_state(&p.work);
    let (s, skipped) = p.send().await.unwrap();
    assert_eq!(source_state(&p.work), before);
    let mut names: Vec<&str> = skipped.iter().map(|s| s.path.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            ".env",
            ".env-prod",
            ".envrc",
            "a.ipynb",
            "art.psd",
            "big",
            "certs/site.pem",
            "conf/.env.local",
            "nested"
        ]
    );
    for tree in [&s.index, &s.worktree] {
        assert!(git_bytes(&p.work, &["grep", "SECRET", tree]).is_empty());
    }
    assert_eq!(
        std::fs::read_to_string(format!("{}/conf/.env.local", p.landed)).unwrap(),
        "committed\n"
    );
    assert!(Path::new(&p.landed).join(".env.example").exists());

    let sub = init_repo();
    let mut p = Pair::new();
    git(
        &p.work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub.path,
            "sub",
        ],
    );
    git(&p.work, &["commit", "-qm", "sub"]);
    assert_eq!(p.take().await.unwrap().1, []);
    write(&p.work, "sub/README.md", "dirty\n");
    let (_, skipped) = p.send().await.unwrap();
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].path, "sub");
}

/// The destination's base may be behind or missing, and what it has is not sent again.
#[tokio::test]
async fn bases() {
    let mut p = Pair::new();
    write(&p.src.path, "base2", "x\n");
    git(&p.src.path, &["add", "-A"]);
    git(&p.src.path, &["commit", "-qm", "base moves"]);
    git(&p.work, &["rebase", "-q", "main"]);
    write(&p.work, "w", "w\n");
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "w"]);
    p.send().await.unwrap();
    assert_same(&p.work, &p.landed, "base behind");
    let first = std::fs::metadata(p.scratch.join("b1")).unwrap().len();
    p.send().await.unwrap();
    assert!(!p.scratch.join("b2").exists(), "nothing new, no bundle");
    assert!(first < 4000, "{first}");

    let mut p = Pair::new();
    let empty = temp_dir();
    git(&empty.path, &["init", "-q", "-b", "elsewhere"]);
    p.dst = empty;
    let (s, _) = p.send().await.unwrap();
    assert_same(&p.work, &p.landed, "base missing");
    assert_eq!(git_out(&p.dst.path, &["rev-parse", "main"]).trim(), s.base);

    // A rebase at the source moves the branch here too, and back.
    write(&p.work, "w", "w\n");
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "w"]);
    p.send().await.unwrap();
    git(&p.work, &["commit", "-q", "--amend", "-m", "reworded"]);
    p.send().await.unwrap();
    assert_same(&p.work, &p.landed, "amended");
}

#[tokio::test]
async fn branches_of_the_destination_are_safe() {
    let mut p = Pair::new();
    git(&p.dst.path, &["checkout", "-q", "-b", "recur/work"]);
    let e = p.send().await.unwrap_err().to_string();
    assert!(e.contains("checked out"), "{e}");
    write(&p.dst.path, "mine", "x");
    git(&p.dst.path, &["add", "-A"]);
    git(&p.dst.path, &["commit", "-qm", "mine"]);
    git(&p.dst.path, &["checkout", "-q", "main"]);
    let tip = git_out(&p.dst.path, &["rev-parse", "recur/work"]);
    let e = p.send().await.unwrap_err().to_string();
    assert!(e.contains("does not have"), "{e}");
    assert_eq!(git_out(&p.dst.path, &["rev-parse", "recur/work"]), tip);
    assert!(!Path::new(&p.landed).exists());
}

#[tokio::test]
async fn unrestore_leaves_the_repository_as_it_was() {
    let mut p = Pair::new();
    write(&p.work, "w", "w\n");
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "w"]);
    git(&p.dst.path, &["branch", "recur/work", "main"]);
    let heads = git_out(&p.dst.path, &["for-each-ref", "refs/heads"]);
    let (s, _) = p.take().await.unwrap();
    let file = p.scratch.join("b");
    let have = known_tips(&p.dst.path).await.unwrap();
    let refs = [format!("{SAVE_REF_PREFIX}p.work/worktree")];
    bundle(&p.src.path, &refs, &have, &file).await.unwrap();
    unbundle(&p.dst.path, &file).await.unwrap();
    let done = restore(Restore {
        repo: &p.dst.path,
        worktree: &p.landed,
        workspace_id: "p.work",
        base_branch: "main",
        state: &s,
    })
    .await
    .unwrap();
    unrestore(&p.dst.path, &p.landed, &s, "main", &done).await;
    assert_eq!(git_out(&p.dst.path, &["for-each-ref", "refs/heads"]), heads);
    assert!(!Path::new(&p.landed).exists());
    p.landed.push('2');
    p.send().await.unwrap();
}

#[tokio::test]
async fn shallow_and_partial_clones() {
    let origin = init_repo();
    for i in 0..4 {
        write(&origin.path, "n", &format!("{i}\n"));
        git(&origin.path, &["add", "-A"]);
        git(&origin.path, &["commit", "-qm", "n"]);
    }
    git(&origin.path, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", origin.path);
    for (arg, full_have) in [
        ("--depth=2", false),
        ("--depth=2", true),
        ("--filter=blob:none", true),
    ] {
        let mut p = Pair::new();
        let clone = temp_dir();
        git_out(&clone.path, &["clone", "-q", arg, &url, "."]);
        let work = format!("{}/w", p.scratch.display());
        git(
            &clone.path,
            &["worktree", "add", "-q", "-b", "recur/work", &work],
        );
        write(&work, "new", "x\n");
        p.dst = temp_dir();
        if full_have {
            git_out(&p.dst.path, &["clone", "-q", &url, "."]);
        } else {
            git(&p.dst.path, &["init", "-q"]);
        }
        p.src = clone;
        p.work = work;
        let r = p.send().await;
        if full_have {
            r.unwrap();
            assert_eq!(files(&p.work), files(&p.landed), "{arg}");
        } else {
            let e = r.unwrap_err().to_string();
            assert!(e.contains("shallow"), "{e}");
        }
    }
}

/// Attributes and config that differ between the two sides change no object.
#[tokio::test]
async fn filters_that_differ() {
    let mut p = Pair::new();
    git(&p.work, &["config", "core.autocrlf", "true"]);
    std::fs::write(format!("{}/crlf", p.work), "a\r\nb\r\n").unwrap();
    std::fs::write(format!("{}/mixed", p.work), "a\r\nb\n").unwrap();
    git_bytes(&p.work, &["add", "crlf"]);
    let (s, _) = p.send().await.unwrap();
    for c in [&s.index, &s.worktree] {
        let tree = format!("{c}^{{tree}}");
        assert_eq!(
            git_out(&p.work, &["rev-parse", &tree]),
            git_out(&p.dst.path, &["rev-parse", &tree])
        );
    }
    assert_eq!(
        git_bytes(&p.work, &["diff", "--cached", "--raw"]),
        git_bytes(&p.landed, &["diff", "--cached", "--raw"])
    );
    assert!(git_bytes(&p.landed, &["diff", "--raw"]).is_empty());
}

#[tokio::test]
async fn sparse_checkout() {
    let mut p = Pair::new();
    write(&p.work, "in/a", "a\n");
    write(&p.work, "out/b", "b\n");
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "two"]);
    git(&p.work, &["sparse-checkout", "set", "in"]);
    assert!(!Path::new(&p.work).join("out/b").exists());
    write(&p.work, "in/a", "changed\n");
    p.send().await.unwrap();
    assert_eq!(
        git_bytes(&p.landed, &["status", "--porcelain"]),
        git_bytes(&p.work, &["status", "--porcelain"])
    );
    assert!(Path::new(&p.landed).join("out/b").exists());
}

/// Files that change while a save is taken give some state they were in.
#[tokio::test]
async fn edits_during_a_capture() {
    let mut p = Pair::new();
    let work = p.work.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let t = std::thread::spawn(move || {
        let mut n = 0u32;
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            std::fs::write(format!("{work}/busy"), format!("{n}\n").repeat(50)).unwrap();
        }
    });
    for _ in 0..5 {
        if let Err(e) = p.send().await {
            assert!(e.to_string().contains("git add"), "{e}");
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    p.send().await.unwrap();
    assert_same(&p.work, &p.landed, "settled");
}

/// Names that are two files elsewhere and one here.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn names_that_are_one_here_are_refused() {
    let p = Pair::new();
    let blob = |text: &str| {
        let file = p.scratch.join("blob");
        std::fs::write(&file, text).unwrap();
        let out = git_out(&p.dst.path, &["hash-object", "-w", &file.to_string_lossy()]);
        out.trim().to_owned()
    };
    let (one, two) = (blob("one"), blob("two"));
    for names in [["e\u{301}", "\u{e9}"], ["Foo", "foo/b"], ["Dir/a", "dir/a"]] {
        let index = p.scratch.join("made").to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&index);
        let env = index_env(Path::new(&index));
        let lines: Vec<u8> = names
            .iter()
            .zip([&one, &two])
            .flat_map(|(n, oid)| format!("100644 {oid}\t{n}\0").into_bytes())
            .collect();
        let add = ["update-index", "-z", "--index-info"];
        super::git(&p.dst.path, &env, &add, Some(lines))
            .await
            .unwrap();
        let tree = text_env(&p.dst.path, &env, &["write-tree"]).await.unwrap();
        let head = rev(&p.dst.path, "HEAD").await.unwrap();
        let index = commit(&p.dst.path, &tree, &head, "i").await.unwrap();
        let state = CodeState {
            object_format: "sha1".into(),
            branch: "odd".into(),
            worktree: commit(&p.dst.path, &tree, &index, "w").await.unwrap(),
            index,
            head,
            ..CodeState::default()
        };
        let heads = git_out(&p.dst.path, &["for-each-ref", "refs/heads"]);
        let r = restore(Restore {
            repo: &p.dst.path,
            worktree: &p.landed,
            workspace_id: "p.work",
            base_branch: "",
            state: &state,
        });
        assert!(r.await.is_err(), "{names:?}");
        assert!(!Path::new(&p.landed).exists(), "{names:?}");
        assert_eq!(git_out(&p.dst.path, &["for-each-ref", "refs/heads"]), heads);
    }
}

/// A branch follows a tip only where nothing of a person's is moved or lost.
#[tokio::test]
async fn a_branch_moves_only_where_nothing_is_lost() {
    const MAIN: &str = "refs/heads/main";
    let repo = init_repo();
    let dir = repo.path.as_str();
    let at = |r: &str| git_out(dir, &["rev-parse", r]).trim().to_owned();
    let first = at("HEAD");
    write(dir, "next", "next\n");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "next"]);
    let next = at("HEAD");
    git(dir, &["reset", "-q", "--hard", &first]);
    // Checked out by a person: not even forward.
    let moved = move_branch(dir, MAIN, &next, false).await;
    assert!(moved.unwrap_err().to_string().contains("checked out"));
    assert_eq!(at("main"), first);
    assert!(!Path::new(dir).join("next").exists());
    // Not checked out, it goes forward and nowhere else.
    git(dir, &["checkout", "-q", "-b", "else"]);
    move_branch(dir, MAIN, &next, false).await.unwrap();
    assert_eq!(at("main"), next);
    assert!(move_branch(dir, MAIN, &first, false).await.is_err());
    assert_eq!(at("main"), next, "what is only there stays");
    // In another worktree, never, whoever's it is.
    let tmp = temp_dir();
    let tree = format!("{}/tree", tmp.path);
    git(dir, &["worktree", "add", "-q", &tree, "main"]);
    for ours in [false, true] {
        assert!(move_branch(dir, MAIN, &first, ours).await.is_err());
        assert_eq!(at("main"), next);
    }
    git(dir, &["worktree", "remove", "--force", &tree]);
    // A checkout this host made itself follows, also back, unless it has changes.
    git(dir, &["checkout", "-q", "main"]);
    write(dir, "next", "changed\n");
    assert!(move_branch(dir, MAIN, &first, true).await.is_err());
    git(dir, &["checkout", "-q", "."]);
    move_branch(dir, MAIN, &first, true).await.unwrap();
    assert_eq!(at("main"), first);
    assert!(!Path::new(dir).join("next").exists());
    // A new branch is made.
    move_branch(dir, "refs/heads/new", &next, false)
        .await
        .unwrap();
    assert_eq!(at("new"), next);
}

/// A save that is only looked at is checked out: a few trees may name as many files as a disk has.
#[tokio::test]
async fn a_save_with_too_many_files_is_not_laid_out() {
    let p = Pair::new();
    let file = p.scratch.join("blob");
    std::fs::write(&file, "x").unwrap();
    let blob = git_out(&p.dst.path, &["hash-object", "-w", &file.to_string_lossy()]);
    let mut entry = format!("100644 blob {}", blob.trim());
    // 10 to the power of 4.
    for _ in 0..4 {
        let tree: String = (0..10).map(|n| format!("{entry}\tf{n}\n")).collect();
        let made = super::git(&p.dst.path, &[], &["mktree"], Some(tree.into_bytes()));
        let made = made.await.unwrap();
        entry = format!("040000 tree {}", String::from_utf8(made).unwrap().trim());
    }
    let tree = entry.rsplit(' ').next().unwrap();
    let head = rev(&p.dst.path, "HEAD").await.unwrap();
    let index = commit(&p.dst.path, tree, &head, "i").await.unwrap();
    let state = CodeState {
        object_format: "sha1".into(),
        branch: "bomb".into(),
        worktree: commit(&p.dst.path, tree, &index, "w").await.unwrap(),
        index,
        head,
        ..CodeState::default()
    };
    let landed = p.scratch.join("bomb").to_string_lossy().into_owned();
    let done = restore_plain(Restore {
        repo: &p.dst.path,
        worktree: &landed,
        workspace_id: "p.bomb",
        base_branch: "main",
        state: &state,
    });
    let e = done.await.unwrap_err();
    assert!(e.to_string().contains("too much"), "{e}");
    assert!(!Path::new(&landed).exists());
}
