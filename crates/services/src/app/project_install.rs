//! A project of another machine, set up here: from its remote, or from a bundle.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_code::copyfiles;
use recur_domain::{Project, SavePart};
use recur_engine::saves::{is_sha, part_of, private_dir, put_piece, read_piece};
use tokio_util::sync::CancellationToken;

use super::{AppServices, err};
use crate::api::ProjectInstall;
use crate::{Error, Result};

const KEEP: Duration = Duration::from_secs(3600);
/// A repository that is sent whole.
const MAX_BUNDLE: i64 = 16 << 30;

/// Of a file that the project copies; it is one frame to another machine.
const MAX_COPIED: u64 = 128 << 10;

/// In the git folder of a checkout a sandbox's snapshot was prepared with (`recur-runners`,
/// `provision.rs`).
const PREPARED: &str = "recur-prepared";
/// In `.git` of a checkout this host made itself, which no clone carries.
const INSTALLED: &str = "recur-installed";

/// A base branch as a ref: `origin/x` is the remote's.
pub(super) fn branch_ref(branch: &str) -> Result<String> {
    let ok = !branch.is_empty()
        && !branch.starts_with(['-', '/', '.'])
        && !branch.contains("..")
        && branch
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b" ~^:?*[\\\"'".contains(&b));
    match ok {
        false => Err(Error::new(format!("{branch:?} is not a branch"))),
        true if branch.starts_with("origin/") => Ok(format!("refs/remotes/{branch}")),
        true => Ok(format!("refs/heads/{branch}")),
    }
}

pub(super) fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn old(path: &Path) -> bool {
    let age = |m: SystemTime| SystemTime::now().duration_since(m).ok();
    let modified = path.metadata().and_then(|m| m.modified()).ok();
    modified.and_then(age).is_some_and(|a| a > KEEP)
}

impl AppServices {
    /// Bundles that leave (`out`) and that arrive.
    fn bundles(&self, out: bool) -> Result<PathBuf> {
        let name = if out { "out" } else { "in" };
        let dir = self.config.data_dir.join("project-bundles").join(name);
        private_dir(&dir).map_err(err)?;
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if old(&e.path()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        Ok(dir)
    }

    fn installable(&self, id: &str) -> Result<Project> {
        let p = self.store().project(id);
        let p = p.ok_or_else(|| Error::new(format!("project {id:?} not found")))?;
        match p.repo_path.is_empty() {
            true => Err(Error::new("this project has no repository")),
            false => Ok(p),
        }
    }

    pub(super) async fn export_project_at(&self, id: &str) -> Result<ProjectInstall> {
        let p = self.computed(self.installable(id)?).await;
        if !p.is_git {
            return Err(Error::new("only a git repository can be set up elsewhere"));
        }
        let remote = recur_git::shared_url(&p.repo_path).await;
        Ok(ProjectInstall {
            token: String::new(),
            name: p.name,
            pic: p.pic,
            color: p.color,
            base_branch: p.base_branch,
            link: p.link,
            remote: remote.unwrap_or_default(),
            bundle: None,
        })
    }

    pub(super) async fn bundle_project_at(&self, id: &str) -> Result<SavePart> {
        let p = self.installable(id)?;
        let repo = recur_git::expand_home(&p.repo_path);
        let refs = recur_git::refs_below(&repo, "refs/heads/")
            .await
            .map_err(err)?;
        let mut names: Vec<String> = refs.into_iter().map(|(name, _)| name).collect();
        // A base that is only the remote's.
        if let Some(base) = p.base_branch.strip_prefix("origin/") {
            names.push(format!("refs/remotes/origin/{base}"));
        }
        let dir = self.bundles(true)?;
        let file = dir.join(format!("{}.new", uuid::Uuid::now_v7().simple()));
        let made = recur_git::bundle(&repo, &names, &[], &file).await;
        if !made.map_err(err)? {
            return Err(Error::new("the repository has no commits yet"));
        }
        self.off_thread(move || part_of(&file, "bundle").map_err(err))
            .await
    }

    pub(super) async fn branch_tip_at(&self, id: &str, branch: &str) -> Result<String> {
        let p = self.installable(id)?;
        let repo = recur_git::expand_home(&p.repo_path);
        let name = branch_ref(branch)?;
        let refs = recur_git::refs_below(&repo, &name).await.map_err(err)?;
        let found = refs.into_iter().find(|(r, _)| *r == name);
        let found = found.map(|(_, oid)| oid);
        found.ok_or_else(|| Error::new(format!("there is no branch {branch} here")))
    }

    pub(super) async fn fetch_branch_tip_at(&self, id: &str, branch: &str) -> Result<String> {
        if let Some(short) = branch.strip_prefix("origin/") {
            branch_ref(branch)?;
            let repo = recur_git::expand_home(&self.installable(id)?.repo_path);
            let fetch = recur_git::command(["fetch", "--end-of-options", "origin", short])
                .current_dir(&repo)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output();
            let _ = tokio::time::timeout(recur_git::REMOTE_FETCH_TIMEOUT, fetch).await;
        }
        self.branch_tip_at(id, branch).await
    }

    pub(super) async fn bundle_branch_at(
        &self,
        id: &str,
        branch: &str,
        have: &[String],
    ) -> Result<SavePart> {
        if !have.iter().all(|h| is_oid(h)) {
            return Err(Error::new("not commits"));
        }
        let p = self.installable(id)?;
        let repo = recur_git::expand_home(&p.repo_path);
        let name = branch_ref(branch)?;
        let dir = self.bundles(true)?;
        let file = dir.join(format!("{}.new", uuid::Uuid::now_v7().simple()));
        let made = recur_git::bundle(&repo, &[name], have, &file).await;
        if !made.map_err(err)? {
            return Err(Error::new("there is nothing to send"));
        }
        self.off_thread(move || part_of(&file, "bundle").map_err(err))
            .await
    }

    pub(super) async fn put_branch_at(
        &self,
        id: &str,
        branch: &str,
        tip: &str,
        bundle: Option<SavePart>,
    ) -> Result<Vec<String>> {
        if !is_oid(tip) {
            return Err(Error::new("not a commit"));
        }
        let p = self.installable(id)?;
        let repo = recur_git::expand_home(&p.repo_path);
        let name = match branch {
            "" => None,
            b => Some(branch_ref(b)?),
        };
        if let Some(b) = bundle {
            let file = self.bundles(false)?.join(&b.sha256);
            if !is_sha(&b.sha256) || !file.is_file() {
                return Err(Error::new("the code did not arrive"));
            }
            recur_git::unbundle(&repo, &file).await.map_err(err)?;
            let _ = std::fs::remove_file(file);
        }
        let want = [tip.to_owned()];
        let here = recur_git::existing_commits(&repo, &want)
            .await
            .map_err(err)?;
        if here.is_empty() || recur_git::complete(&repo, &want).await.is_err() {
            return recur_git::known_tips(&repo).await.map_err(err);
        }
        let Some(name) = name else {
            return Ok(Vec::new());
        };
        let git = Path::new(&repo).join(".git");
        let ours = [INSTALLED, PREPARED].iter().any(|f| git.join(f).is_file());
        recur_git::move_branch(&repo, &name, tip, ours)
            .await
            .map_err(err)?;
        Ok(Vec::new())
    }

    pub(super) async fn read_project_bundle_at(&self, sha: String, offset: i64) -> Result<String> {
        if !is_sha(&sha) {
            return Err(Error::new("not a bundle"));
        }
        let path = self.bundles(true)?.join(sha);
        self.off_thread(move || read_piece(&path, offset).map_err(err))
            .await
    }

    pub(super) async fn put_project_bundle_at(
        &self,
        part: SavePart,
        offset: i64,
        data: String,
    ) -> Result<i64> {
        if !is_sha(&part.sha256) || !(1..=MAX_BUNDLE).contains(&part.size) {
            return Err(Error::new("not a bundle, or too large a one"));
        }
        let dir = self.bundles(false)?;
        self.off_thread(move || put_piece(&dir, &part, offset, &data).map_err(err))
            .await
    }

    pub(super) async fn install_project_at(&self, i: ProjectInstall) -> Result<Project> {
        // One at a time, so that a second call finds what the first made.
        let _one = self.installing.lock().await;
        let key = match i.link.is_empty() {
            false => i.link.clone(),
            true => recur_git::join_key(&i.remote).unwrap_or_default(),
        };
        if !key.is_empty() {
            let all = self.list_projects_sync().await;
            if let Some(p) = all.into_iter().find(|p| p.join_key == key) {
                return Ok(p);
            }
        }
        if let Some(p) = self.adopt_prepared(&i, &key).await? {
            return Ok(p);
        }
        let cancel = CancellationToken::new();
        self.installs.lock().insert(i.token.clone(), cancel.clone());
        let dest = self.free_folder(&i)?;
        let path = dest.to_string_lossy().into_owned();
        let installed = tokio::select! {
            () = cancel.cancelled() => Err(Error::new("it was cancelled")),
            r = self.put_project(&i, &path) => r,
        };
        self.installs.lock().remove(&i.token);
        if installed.is_err() {
            let _ = tokio::fs::remove_dir_all(&dest).await;
        } else if let Some(b) = &i.bundle {
            let _ = std::fs::remove_file(self.bundles(false)?.join(&b.sha256));
        }
        installed
    }

    /// The checkout a sandbox's snapshot was prepared with, for the project it is of. Only its
    /// code and its remote are of use, and both are checked as any.
    async fn adopt_prepared(&self, i: &ProjectInstall, key: &str) -> Result<Option<Project>> {
        let root = self.home()?.join("Recur");
        for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let path = e.path();
            if !path.join(".git").join(PREPARED).is_file() {
                continue;
            }
            let path = path.to_string_lossy().into_owned();
            let remote = recur_git::shared_url(&path).await;
            let same =
                remote.as_deref().and_then(recur_git::join_key) == recur_git::join_key(&i.remote);
            if !same || key.is_empty() {
                continue;
            }
            return self.add_installed(i, &path).await.map(Some);
        }
        Ok(None)
    }

    async fn add_installed(&self, i: &ProjectInstall, path: &str) -> Result<Project> {
        let project = Project {
            name: i.name.clone(),
            pic: i.pic.clone(),
            color: i.color.clone(),
            base_branch: i.base_branch.clone(),
            link: i.link.clone(),
            repo_path: path.to_owned(),
            ..Project::default()
        };
        self.add_project_at(project).await
    }

    async fn put_project(&self, i: &ProjectInstall, path: &str) -> Result<Project> {
        let base = i.base_branch.as_str();
        match &i.bundle {
            None => recur_git::clone_into(&i.remote, path).await.map_err(err)?,
            Some(b) => {
                let file = self.bundles(false)?.join(&b.sha256);
                if !is_sha(&b.sha256) || !file.is_file() {
                    return Err(Error::new("the code did not arrive"));
                }
                let remote = match recur_git::join_key(&i.remote) {
                    Some(_) => i.remote.as_str(),
                    None => "",
                };
                let branch = base.strip_prefix("origin/").unwrap_or(base);
                let file = file.to_string_lossy().into_owned();
                let cloned = recur_git::clone_bundle(&file, path, branch, remote).await;
                cloned.map_err(err)?;
            }
        }
        std::fs::write(Path::new(path).join(".git").join(INSTALLED), "").map_err(err)?;
        self.add_installed(i, path).await
    }

    /// The checkout and patterns of a project, as they are now.
    async fn copies_of(&self, id: &str) -> Result<(String, String)> {
        let p = self.computed(self.installable(id)?).await;
        Ok((recur_git::expand_home(&p.repo_path), p.copy_files))
    }

    pub(super) async fn copied_files_at(&self, id: &str) -> Result<Vec<String>> {
        let (root, patterns) = self.copies_of(id).await?;
        let at = root.clone();
        let all = self
            .off_thread(move || {
                let mut all = copyfiles::files(&at, &patterns).map_err(err)?;
                all.retain(|f| {
                    let m = std::fs::metadata(Path::new(&at).join(f));
                    m.is_ok_and(|m| m.len() <= MAX_COPIED)
                });
                Ok(all)
            })
            .await?;
        // What is committed travels with the code, and what is not ignored is work.
        let ignored = recur_git::ignored_set(&root, &all)
            .await
            .unwrap_or_default();
        Ok(all.into_iter().filter(|f| ignored.contains(f)).collect())
    }

    pub(super) async fn missing_files_at(
        &self,
        id: &str,
        paths: Vec<String>,
    ) -> Result<Vec<String>> {
        let (root, patterns) = self.copies_of(id).await?;
        let patterns = copyfiles::parse_patterns(&patterns);
        let plain = |p: &String| {
            let at = Path::new(p);
            let within = at
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
            within && !p.ends_with('/') && !at.starts_with(".git")
        };
        let mut want: Vec<String> = paths
            .into_iter()
            .filter(|p| plain(p) && copyfiles::matches(p, &patterns))
            .collect();
        let ignored = recur_git::ignored_set(&root, &want)
            .await
            .unwrap_or_default();
        want.retain(|p| ignored.contains(p));
        self.off_thread(move || {
            let here = |p: &String| Path::new(&root).join(p).symlink_metadata().is_ok();
            want.retain(|p| !here(p));
            Ok(want)
        })
        .await
    }

    pub(super) async fn read_copied_at(&self, id: &str, path: String) -> Result<String> {
        if !self.copied_files_at(id).await?.contains(&path) {
            return Err(Error::new("not a file the project copies"));
        }
        let (root, _) = self.copies_of(id).await?;
        self.off_thread(move || {
            let file = copyfiles::inside(&root, &path).map_err(err)?;
            Ok(STANDARD.encode(std::fs::read(file).map_err(err)?))
        })
        .await
    }

    pub(super) async fn put_copied_at(&self, id: &str, path: String, data: &str) -> Result<()> {
        let bytes = STANDARD.decode(data).map_err(err)?;
        let missing = self.missing_files_at(id, vec![path.clone()]).await?;
        if missing.is_empty() || bytes.len() as u64 > MAX_COPIED {
            return Err(Error::new("not a file the project copies here"));
        }
        let (root, _) = self.copies_of(id).await?;
        self.off_thread(move || copyfiles::put_new(&root, &path, &bytes).map_err(err))
            .await
    }

    fn home(&self) -> Result<PathBuf> {
        Ok(match &self.config.home {
            Some(h) => h.clone(),
            None => recur_project::home::user_home_dir().map_err(err)?.into(),
        })
    }

    /// A new folder of `~/Recur` named after the repository.
    fn free_folder(&self, i: &ProjectInstall) -> Result<PathBuf> {
        let root = self.home()?.join("Recur");
        std::fs::create_dir_all(&root).map_err(err)?;
        let remote = i.remote.trim_end_matches('/').trim_end_matches(".git");
        let name = remote.rsplit(['/', ':']).next().unwrap_or_default();
        let name = if name.is_empty() { &i.name } else { name };
        let safe = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
        let name: String = name
            .chars()
            .map(|c| if safe(c) { c } else { '-' })
            .collect();
        let name = name.trim_matches(['.', '-']);
        let name = if name.is_empty() { "project" } else { name };
        let mut path = root.join(name);
        let mut n = 2;
        while path.exists() {
            path = root.join(format!("{name}-{n}"));
            n += 1;
        }
        Ok(path)
    }
}
