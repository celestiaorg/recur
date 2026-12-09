//! The saves a Manager keeps, below `<data>/saves`:
//!
//! - `parts/<aa>/<sha256>`: rows and files, shared by every save that names them
//! - `repos/<project>.git`: a bare repository per project, with the code of its workspaces' saves
//! - `workspaces/<id>/<number>.json`: a manifest, written last, so a save is there whole or not
//!
//! Numbers grow per workspace and are never used again while the workspace has saves.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use recur_domain::{SaveHave, SaveManifest, SavePart};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::import::{check_manifest, checkpoints, finish_part, half_received};
use super::take::{io_err, is_sha, private_dir, read_piece, safe_id, write_private};
use crate::core::{EngineError, Result};

/// Every save of the last ones is kept, and one a day before that.
pub(crate) const KEEP_LAST: usize = 5;
const KEEP_DAYS: i64 = 7;
const DAY: i64 = 86_400_000;
/// A part nobody names yet may belong to a save on its way.
const PART_AGE: Duration = Duration::from_secs(86_400);

/// One kept save.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub number: i64,
    /// The repository its code is in.
    pub repo: String,
    pub manifest: SaveManifest,
}

/// See the module. Calls that change it wait for each other.
pub struct SaveStore {
    pub(super) dir: PathBuf,
    writing: tokio::sync::Mutex<()>,
}

impl SaveStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join("saves");
        for d in ["parts", "repos", "workspaces", "bundles"] {
            private_dir(&dir.join(d)).map_err(io_err)?;
        }
        Ok(Self {
            dir,
            writing: tokio::sync::Mutex::default(),
        })
    }

    pub(super) fn part(&self, sha: &str) -> PathBuf {
        self.part_dir(sha).join(sha)
    }

    fn part_dir(&self, sha: &str) -> PathBuf {
        self.dir.join("parts").join(&sha[..2])
    }

    fn workspace(&self, id: &str) -> Result<PathBuf> {
        if !safe_id(id) {
            return Err("not a workspace".into());
        }
        Ok(self.dir.join("workspaces").join(id))
    }

    pub(super) fn repo(&self, key: &str) -> PathBuf {
        let name = recur_base::hex(Sha256::digest(key));
        self.dir.join("repos").join(format!("{}.git", &name[..32]))
    }

    /// How much of a part is here.
    pub fn received(&self, part: &SavePart) -> i64 {
        if !is_sha(&part.sha256) {
            return 0;
        }
        let whole = self.part(&part.sha256);
        if whole.is_file() {
            return part.size;
        }
        half_received(&whole.with_extension("part"), part.size)
    }

    /// The saves of a workspace, oldest first.
    pub fn list(&self, id: &str) -> Result<Vec<Saved>> {
        let mut out: Vec<Saved> = Vec::new();
        for e in std::fs::read_dir(self.workspace(id)?)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
        {
            if e.path().extension().is_some_and(|x| x == "json") {
                let raw = std::fs::read(e.path()).map_err(io_err)?;
                out.push(serde_json::from_slice(&raw).map_err(io_err)?);
            }
        }
        out.sort_by_key(|s| s.number);
        Ok(out)
    }

    pub fn newest(&self, id: &str) -> Result<Option<Saved>> {
        Ok(self.list(id)?.pop())
    }

    /// The workspaces that have saves.
    pub fn workspaces(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.dir.join("workspaces"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        out.sort();
        out
    }

    /// What a next save of the workspace need not bring.
    pub async fn have(&self, id: &str, project: &str) -> Result<SaveHave> {
        let parts = match self.newest(id)? {
            Some(s) => s
                .manifest
                .parts
                .into_iter()
                .filter(|p| self.part(&p.sha256).is_file())
                .map(|p| p.sha256)
                .collect(),
            None => Vec::new(),
        };
        let repo = self.repo(project);
        let commits = if repo.is_dir() {
            recur_git::known_tips(&repo.to_string_lossy())
                .await
                .map_err(io_err)?
        } else {
            Vec::new()
        };
        Ok(SaveHave { parts, commits })
    }

    /// Adds a piece of a part, in base64, and answers how much of it is here.
    pub async fn put_part(&self, part: &SavePart, offset: i64, data: &str) -> Result<i64> {
        if !is_sha(&part.sha256) {
            return Err("not a part of a save".into());
        }
        let _one = self.writing.lock().await;
        let dir = self.part_dir(&part.sha256);
        private_dir(&dir).map_err(io_err)?;
        let (part, data) = (part.clone(), data.to_owned());
        tokio::task::spawn_blocking(move || super::import::put_piece(&dir, &part, offset, &data))
            .await
            .map_err(io_err)?
    }

    /// Keeps a save whose parts are here, and answers its number. The same save again is the
    /// one that is here.
    pub async fn commit(&self, project: &str, m: &SaveManifest) -> Result<i64> {
        check_manifest(m)?;
        let _one = self.writing.lock().await;
        let dir = self.workspace(&m.workspace_id)?;
        private_dir(&dir).map_err(io_err)?;
        let last = self.newest(&m.workspace_id)?;
        if let Some(l) = &last {
            if l.manifest.generation > m.generation {
                return Err("this save is of an owner before the last".into());
            }
            let same = SaveManifest {
                code: recur_domain::SaveCode {
                    bundle: None,
                    ..m.code.clone()
                },
                ..m.clone()
            };
            if l.manifest == same {
                return Ok(l.number);
            }
        }
        for p in &m.parts {
            if !self.part(&p.sha256).is_file() {
                return Err(EngineError(format!("part {:?} is missing", p.name)));
            }
        }
        let repo = self.repo(project);
        if !repo.is_dir() {
            recur_git::init_bare(&repo, &m.code.object_format)
                .await
                .map_err(io_err)?;
        }
        let git = repo.to_string_lossy().into_owned();
        if let Some(b) = &m.code.bundle {
            recur_git::unbundle(&git, &self.part(&b.sha256))
                .await
                .map_err(|e| EngineError(format!("the code did not arrive: {e}")))?;
        }
        let points = checkpoints(m, &|p| self.part_dir(&p.sha256))?;
        let mut tips = vec![m.code.worktree.clone()];
        if !m.code.base.is_empty() {
            tips.push(m.code.base.clone());
        }
        tips.extend(points.iter().map(|(_, oid)| oid.clone()));
        recur_git::complete(&git, &tips)
            .await
            .map_err(|e| EngineError(format!("the code did not arrive whole: {e}")))?;
        let number = last.map_or(1, |l| l.number + 1);
        let below = format!("{}{}/", recur_git::SAVE_REF_PREFIX, m.workspace_id);
        let mut refs = vec![(format!("{below}{number}/worktree"), m.code.worktree.clone())];
        if !m.code.base.is_empty() {
            refs.push((format!("{below}{number}/base"), m.code.base.clone()));
        }
        let below = format!("{}{}/", recur_git::CHECKPOINT_REF_PREFIX, m.workspace_id);
        refs.extend(
            points
                .into_iter()
                .map(|(name, oid)| (format!("{below}{name}"), oid)),
        );
        recur_git::update_refs(&git, &refs).await.map_err(io_err)?;
        let mut saved = Saved {
            number,
            repo: project.to_owned(),
            manifest: m.clone(),
        };
        let bundle = saved.manifest.code.bundle.take();
        let tmp = dir.join(format!("{number}.new"));
        write_private(&tmp, &serde_json::to_vec(&saved).map_err(io_err)?).map_err(io_err)?;
        std::fs::rename(&tmp, dir.join(format!("{number}.json"))).map_err(io_err)?;
        if let Ok(d) = std::fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        if let Some(b) = bundle {
            let _ = std::fs::remove_file(self.part(&b.sha256));
        }
        Ok(number)
    }

    /// The save as it can be imported where `commits` are known: its manifest with a bundle of
    /// the code that is missing there. Its parts are read with [`SaveStore::read_part`].
    pub async fn for_import(&self, saved: &Saved, commits: &[String]) -> Result<SaveManifest> {
        let mut m = saved.manifest.clone();
        // A save just taken still names the bundle it came in, which `commit` deleted.
        m.code.bundle = None;
        let git = self.repo(&saved.repo).to_string_lossy().into_owned();
        let below = format!(
            "{}{}/{}/",
            recur_git::SAVE_REF_PREFIX,
            m.workspace_id,
            saved.number
        );
        let points = format!("{}{}/", recur_git::CHECKPOINT_REF_PREFIX, m.workspace_id);
        let mut refs = Vec::new();
        for prefix in [&below, &points] {
            refs.extend(
                recur_git::refs_below(&git, prefix)
                    .await
                    .map_err(io_err)?
                    .into_iter()
                    .map(|(r, _)| r),
            );
        }
        // A later save may have moved them.
        let points = checkpoints(&m, &|p| self.part_dir(&p.sha256))?;
        refs.extend(points.into_iter().map(|(_, oid)| oid));
        let bundles = self.dir.join("bundles");
        let tmp = bundles.join(format!("{}.new", uuid::Uuid::now_v7().simple()));
        if recur_git::bundle(&git, &refs, commits, &tmp)
            .await
            .map_err(io_err)?
        {
            let part = tokio::task::spawn_blocking(move || -> Result<SavePart> {
                let size = std::fs::metadata(&tmp).map_err(io_err)?.len() as i64;
                let mut f = std::fs::File::open(&tmp).map_err(io_err)?;
                let sha256 = super::import::hash(&mut f).map_err(io_err)?;
                finish_part(&tmp, &bundles.join(&sha256), &sha256)?;
                Ok(SavePart {
                    name: super::take::CODE_PART.into(),
                    sha256,
                    size,
                })
            })
            .await
            .map_err(io_err)??;
            m.code.bundle = Some(part);
        }
        Ok(m)
    }

    /// A piece of a part or of a bundle for an import, in base64. Empty past its end.
    pub async fn read_part(&self, sha256: &str, offset: i64) -> Result<String> {
        if !is_sha(sha256) {
            return Err("not a part of a save".into());
        }
        let (part, bundle) = (self.part(sha256), self.dir.join("bundles").join(sha256));
        tokio::task::spawn_blocking(move || {
            let path = if part.is_file() { part } else { bundle };
            read_piece(&path, offset).map_err(io_err)
        })
        .await
        .map_err(io_err)?
    }

    /// Whether a bundle made for an import is still here.
    pub fn has_bundle(&self, b: &SavePart) -> bool {
        is_sha(&b.sha256) && self.dir.join("bundles").join(&b.sha256).is_file()
    }

    /// The base branch of a save as a bundle that a project can be cloned from, where no machine
    /// has it any more. `None` when the save has no base.
    pub async fn project_bundle(&self, saved: &Saved) -> Result<Option<SavePart>> {
        let code = &saved.manifest.code;
        let base = code
            .base_branch
            .strip_prefix("origin/")
            .unwrap_or(&code.base_branch);
        if code.base.is_empty() || base.is_empty() {
            return Ok(None);
        }
        let git = self.repo(&saved.repo).to_string_lossy().into_owned();
        let branch = format!("refs/heads/{base}");
        recur_git::update_refs(&git, &[(branch.clone(), code.base.clone())])
            .await
            .map_err(io_err)?;
        let bundles = self.dir.join("bundles");
        let tmp = bundles.join(format!("{}.new", uuid::Uuid::now_v7().simple()));
        let made = recur_git::bundle(&git, &[branch], &[], &tmp).await;
        if !made.map_err(io_err)? {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || super::import::part_of(&tmp, "bundle"))
            .await
            .map_err(io_err)?
            .map(Some)
    }

    /// Drops a bundle made for an import.
    pub fn drop_bundle(&self, m: &SaveManifest) {
        if let Some(b) = &m.code.bundle
            && is_sha(&b.sha256)
        {
            let _ = std::fs::remove_file(self.dir.join("bundles").join(&b.sha256));
        }
    }

    /// Drops saves that are no longer kept: of each workspace the last ones stay, and one a day
    /// for a week. Then parts and code no save names. The newest save always stays.
    pub async fn prune(&self, now_ms: i64) -> Result<()> {
        let _one = self.writing.lock().await;
        let mut repos = HashSet::new();
        for id in self.workspaces() {
            let list = self.list(&id)?;
            let keep = kept(&list, now_ms);
            for s in list.iter().filter(|s| !keep.contains(&s.number)) {
                self.forget(&id, s).await?;
                repos.insert(s.repo.clone());
            }
        }
        self.sweep(&repos).await
    }

    /// Drops every save of a workspace.
    pub async fn delete(&self, id: &str) -> Result<()> {
        let _one = self.writing.lock().await;
        let mut repos = HashSet::new();
        for s in self.list(id)? {
            self.forget(id, &s).await?;
            let git = self.repo(&s.repo).to_string_lossy().into_owned();
            let checkpoints = format!("{}{id}/", recur_git::CHECKPOINT_REF_PREFIX);
            let gone = recur_git::refs_below(&git, &checkpoints)
                .await
                .map_err(io_err)?;
            let gone: Vec<_> = gone.into_iter().map(|(r, _)| (r, String::new())).collect();
            recur_git::update_refs(&git, &gone).await.map_err(io_err)?;
            repos.insert(s.repo);
        }
        let _ = std::fs::remove_dir_all(self.workspace(id)?);
        self.sweep(&repos).await
    }

    /// The manifest goes first: a crash leaves refs and parts of nothing.
    async fn forget(&self, id: &str, s: &Saved) -> Result<()> {
        std::fs::remove_file(self.workspace(id)?.join(format!("{}.json", s.number)))
            .map_err(io_err)?;
        let git = self.repo(&s.repo).to_string_lossy().into_owned();
        let below = format!("{}{id}/{}/", recur_git::SAVE_REF_PREFIX, s.number);
        let gone = recur_git::refs_below(&git, &below).await.map_err(io_err)?;
        let gone: Vec<_> = gone.into_iter().map(|(r, _)| (r, String::new())).collect();
        recur_git::update_refs(&git, &gone).await.map_err(io_err)
    }

    async fn sweep(&self, repos: &HashSet<String>) -> Result<()> {
        let mut named = HashSet::new();
        for id in self.workspaces() {
            for s in self.list(&id)? {
                named.extend(s.manifest.parts.into_iter().map(|p| p.sha256));
            }
        }
        for path in files_below(&self.dir.join("parts"))
            .into_iter()
            .chain(files_below(&self.dir.join("bundles")))
        {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let young = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .is_ok_and(|m| {
                    SystemTime::now()
                        .duration_since(m)
                        .is_ok_and(|d| d < PART_AGE)
                });
            if !named.contains(name.as_ref()) && !young {
                let _ = std::fs::remove_file(&path);
            }
        }
        for r in repos {
            recur_git::gc(&self.repo(r).to_string_lossy())
                .await
                .map_err(io_err)?;
        }
        Ok(())
    }

    /// Bytes on disk: all of it, and what each workspace's saves name (a part that two share
    /// counts for both; code is in neither).
    pub fn sizes(&self) -> Result<(u64, BTreeMap<String, u64>)> {
        let total = files_below(&self.dir)
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        let mut each = BTreeMap::new();
        for id in self.workspaces() {
            let parts: BTreeMap<String, i64> = self
                .list(&id)?
                .into_iter()
                .flat_map(|s| s.manifest.parts)
                .map(|p| (p.sha256, p.size))
                .collect();
            each.insert(id, parts.values().map(|n| *n as u64).sum());
        }
        Ok((total, each))
    }

    /// Bytes on disk: all of it, and what one machine's saves are, whose repositories are named
    /// `<place>/…`, with their code.
    pub fn held(&self, place: &str) -> Result<(u64, u64)> {
        let size = |dir: &Path| -> u64 {
            let files = files_below(dir);
            let sizes = files.iter().filter_map(|p| std::fs::metadata(p).ok());
            sizes.map(|m| m.len()).sum()
        };
        let (mut parts, mut repos) = (BTreeMap::new(), HashSet::new());
        let below = format!("{place}/");
        for id in self.workspaces() {
            for s in self.list(&id)? {
                if s.repo.starts_with(&below) {
                    parts.extend(s.manifest.parts.into_iter().map(|p| (p.sha256, p.size)));
                    repos.insert(s.repo);
                }
            }
        }
        let code: u64 = repos.iter().map(|r| size(&self.repo(r))).sum();
        Ok((
            size(&self.dir),
            code + parts.values().map(|n| *n as u64).sum::<u64>(),
        ))
    }
}

fn kept(list: &[Saved], now: i64) -> HashSet<i64> {
    let mut keep: HashSet<i64> = list
        .iter()
        .rev()
        .take(KEEP_LAST)
        .map(|s| s.number)
        .collect();
    let mut days = HashSet::new();
    for s in list.iter().rev() {
        let day = s.manifest.taken_at / DAY;
        if now - s.manifest.taken_at < KEEP_DAYS * DAY && days.insert(day) {
            keep.insert(s.number);
        }
    }
    keep
}

pub(crate) fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
    {
        match e.file_type() {
            Ok(t) if t.is_dir() => out.extend(files_below(&e.path())),
            Ok(_) => out.push(e.path()),
            Err(_) => {}
        }
    }
    out
}
