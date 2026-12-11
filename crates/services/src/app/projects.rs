//! `ProjectsService`: projects and sidebar groups, base-branch pickers,
//! copy-file previews and scheduled prompts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use futures::StreamExt as _;
use recur_domain::{
    BranchChoice, CopyFilesPreview, Project, ProjectGroup, SavePart, ScheduledPrompt,
    next_scheduled_time,
};
use recur_git::LOCAL_BRANCH_GROUP;
use tokio_util::sync::CancellationToken;

use super::rt::{blocking, own, rt};
use super::{AppServices, err};
use crate::api::{DirEntry, DirListing, ProjectInstall, ProjectsService};
use crate::{Error, Result};

/// Parallel `is_repo` probes when listing projects, so boot does not spawn
/// one git process per project unbounded.
const IS_GIT_PROBE_CONCURRENCY: usize = 8;

use recur_engine::projects::{BRANCH_TIMEOUT, suggest_base_branch};

/// The grouped base-branch picker for a checkout. `def` is promoted within its
/// group, never prepended as its own heading. With `fold_missing` (a saved
/// project) a configured default absent from the repo is still listed;
/// otherwise only refs that resolve are folded in.
pub(crate) async fn list_branch_choices(
    repo_path: &str,
    def: &str,
    fold_missing: bool,
) -> Vec<BranchChoice> {
    let def = def.trim();
    // Non-git folders host no workspaces: no invented "main".
    if repo_path.is_empty() || !recur_git::is_repo(repo_path).await {
        return Vec::new();
    }
    let fallback = || {
        if fold_missing && !def.is_empty() {
            vec![BranchChoice {
                name: def.to_owned(),
                group: LOCAL_BRANCH_GROUP.into(),
            }]
        } else {
            Vec::new()
        }
    };
    let mgr = recur_git::Manager::new(repo_path, "");
    let work = async {
        let mut remotes = mgr.remotes().await.unwrap_or_default();
        remotes.sort();
        let remote_branches = mgr.list_remote_branches().await.unwrap_or_default();
        let Ok(mut local) = mgr.list_local_branches().await else {
            return None;
        };
        let mut by_remote: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for b in remote_branches {
            if let Some((remote, _)) = recur_git::parse_remote_tracking_ref(&remotes, &b) {
                by_remote.entry(remote).or_default().push(b);
            }
        }
        let inject = !def.is_empty() && (fold_missing || mgr.commit_exists(def).await);
        if inject {
            if let Some((remote, _)) = recur_git::parse_remote_tracking_ref(&remotes, def) {
                let list = by_remote.entry(remote.clone()).or_default();
                if !list.iter().any(|b| b == def) {
                    list.insert(0, def.to_owned());
                }
                if !remotes.contains(&remote) {
                    remotes.push(remote);
                    remotes.sort();
                }
            } else if !local.iter().any(|b| b == def) {
                local.insert(0, def.to_owned());
            }
        }
        Some((remotes, by_remote, local))
    };
    let Ok(Some((remotes, by_remote, local))) = tokio::time::timeout(BRANCH_TIMEOUT, work).await
    else {
        return fallback();
    };

    let mut out: Vec<BranchChoice> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut append_group = |group: &str, names: &[String]| {
        let ordered = names
            .iter()
            .filter(|n| *n == def)
            .take(1)
            .chain(names.iter().filter(|n| *n != def));
        for n in ordered {
            if seen.insert(n.clone()) {
                out.push(BranchChoice {
                    name: n.clone(),
                    group: group.to_owned(),
                });
            }
        }
    };
    for remote in &remotes {
        if let Some(names) = by_remote.get(remote) {
            append_group(remote, names);
        }
    }
    // BTreeMap iteration sorts the extra remotes.
    for (remote, names) in &by_remote {
        if !remotes.contains(remote) {
            append_group(remote, names);
        }
    }
    append_group(LOCAL_BRANCH_GROUP, &local);
    if out.is_empty() {
        return fallback();
    }
    out
}

impl AppServices {
    /// `is_git` (UI gating of worktree creation) and `join_key` are computed, not persisted.
    pub(crate) async fn computed(&self, mut p: Project) -> Project {
        p.is_git = recur_git::is_repo(&p.repo_path).await;
        p.join_key = match p.link.is_empty() {
            false => p.link.clone(),
            true if p.is_git => self.remote_key(&p.repo_path).await,
            true => String::new(),
        };
        p
    }

    /// The checkout's remote, asked of git again only when its config changed.
    async fn remote_key(&self, repo_path: &str) -> String {
        let config = Path::new(&recur_git::expand_home(repo_path)).join(".git/config");
        let changed = config.metadata().and_then(|m| m.modified()).ok();
        if let Some((at, key)) = self.remote_keys.lock().get(repo_path)
            && changed == Some(*at)
        {
            return key.clone();
        }
        let key = recur_git::checkout_join_key(repo_path).await;
        if let Some(at) = changed {
            let mut keys = self.remote_keys.lock();
            keys.insert(repo_path.to_owned(), (at, key.clone()));
        }
        key
    }

    pub(crate) async fn list_projects_sync(&self) -> Vec<Project> {
        let projects = self.store().projects().unwrap_or_default();
        futures::stream::iter(projects)
            .map(|p| self.computed(p))
            .buffered(IS_GIT_PROBE_CONCURRENCY)
            .collect()
            .await
    }

    pub(crate) async fn get_project_at(&self, id: &str) -> Result<Project> {
        let p = self
            .store()
            .project(id)
            .ok_or_else(|| Error::new(format!("project {:?} not found", id)))?;
        Ok(self.computed(p).await)
    }

    fn check_group(&self, group_id: &str) -> Result<()> {
        if !group_id.is_empty() && !self.store().has_project_group(group_id) {
            return Err(Error::new(format!(
                "project group {:?} not found",
                group_id
            )));
        }
        Ok(())
    }

    pub(crate) async fn add_project_at(&self, p: Project) -> Result<Project> {
        self.check_group(&p.group_id)?;
        let saved = self.engine.add_project(p).await.map_err(err)?;
        Ok(self.computed(saved).await)
    }

    async fn preview_copy_files_at(&self, project_id: &str, patterns: String) -> CopyFilesPreview {
        let p = match self.get_project_at(project_id).await {
            Ok(p) => p,
            Err(e) => {
                return CopyFilesPreview {
                    error: e.message,
                    ..Default::default()
                };
            }
        };
        blocking(move || {
            Ok(recur_code::copyfiles::preview(
                &CancellationToken::new(),
                None,
                &p.repo_path,
                &patterns,
            ))
        })
        .await
        .unwrap_or_default()
    }

    async fn save_scheduled_prompt_at(&self, p: ScheduledPrompt) -> Result<ScheduledPrompt> {
        let catalog = self.model_catalog(false).await;
        if catalog
            .iter()
            .any(|g| g.models.iter().any(|m| m.model_ref == p.model))
        {
            return self.engine.save_scheduled_prompt(p).await.map_err(err);
        }
        Err(Error::new("choose an available model"))
    }
}

const MAX_DIRS: usize = 2000;

fn list_directories(path: &str, hidden: bool) -> Result<DirListing> {
    let path = match path.trim() {
        "" => recur_project::home::user_home_dir().map_err(err)?,
        p => recur_git::expand_home(p),
    };
    if !Path::new(&path).is_absolute() {
        return Err(Error::new(format!("{path}: not an absolute path")));
    }
    let path = PathBuf::from(recur_domain::path::clean(&path));
    let read =
        std::fs::read_dir(&path).map_err(|e| Error::new(format!("{}: {e}", path.display())))?;
    let mut dirs: Vec<DirEntry> = read
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let dir = (hidden || !name.starts_with('.')) && e.path().is_dir();
            dir.then(|| DirEntry {
                name,
                path: e.path().to_string_lossy().into_owned(),
                repo: e.path().join(".git").exists(),
            })
        })
        .collect();
    dirs.sort_by_cached_key(|d| d.name.to_lowercase());
    let truncated = dirs.len() > MAX_DIRS;
    dirs.truncate(MAX_DIRS);
    let parent = path.parent().map(|p| p.to_string_lossy().into_owned());
    Ok(DirListing {
        parent: parent.unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        dirs,
        truncated,
    })
}

/// The next three run times.
pub(crate) fn preview_scheduled_prompt(
    p: &ScheduledPrompt,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    let mut after = now;
    for _ in 0..3 {
        match next_scheduled_time(p, after).map_err(err)? {
            Some(next) => {
                out.push(next.timestamp_millis());
                after = next.with_timezone(&chrono::Utc);
            }
            None => {
                if out.is_empty() && !p.on_startup() && !p.is_watch() {
                    return Err(Error::new("choose a future date and time"));
                }
                break;
            }
        }
    }
    Ok(out)
}

#[async_trait]
impl ProjectsService for AppServices {
    async fn export_project(&self, project_id: &str) -> Result<ProjectInstall> {
        rt!(self, project_id => |s| s.export_project_at(&project_id).await)
    }

    async fn branch_tip(&self, project_id: &str, branch: &str) -> Result<String> {
        rt!(self, project_id, branch => |s| s.branch_tip_at(&project_id, &branch).await)
    }

    async fn fetch_branch_tip(&self, project_id: &str, branch: &str) -> Result<String> {
        rt!(self, project_id, branch => |s| s.fetch_branch_tip_at(&project_id, &branch).await)
    }

    async fn bundle_branch(
        &self,
        project_id: &str,
        branch: &str,
        have: &[String],
    ) -> Result<SavePart> {
        rt!(self, project_id, branch, have => |s| {
            s.bundle_branch_at(&project_id, &branch, &have).await
        })
    }

    async fn put_branch(
        &self,
        project_id: &str,
        branch: &str,
        tip: &str,
        bundle: &Option<SavePart>,
    ) -> Result<Vec<String>> {
        let bundle = bundle.clone();
        rt!(self, project_id, branch, tip => |s| {
            s.put_branch_at(&project_id, &branch, &tip, bundle).await
        })
    }

    async fn bundle_project(&self, project_id: &str) -> Result<SavePart> {
        rt!(self, project_id => |s| s.bundle_project_at(&project_id).await)
    }

    async fn read_project_bundle(&self, sha256: &str, offset: i64) -> Result<String> {
        rt!(self, sha256, offset => |s| s.read_project_bundle_at(sha256, offset).await)
    }

    async fn put_project_bundle(&self, part: &SavePart, offset: i64, data: &str) -> Result<i64> {
        rt!(self, part, offset, data => |s| s.put_project_bundle_at(part, offset, data).await)
    }

    async fn install_project(&self, install: &ProjectInstall) -> Result<Project> {
        rt!(self, install => |s| s.install_project_at(install).await)
    }

    async fn cancel_project_install(&self, token: &str) -> Result<()> {
        if let Some(c) = self.installs.lock().get(token) {
            c.cancel();
        }
        Ok(())
    }

    async fn list_copied_files(&self, project_id: &str) -> Result<Vec<String>> {
        rt!(self, project_id => |s| s.copied_files_at(&project_id).await)
    }

    async fn missing_copied_files(
        &self,
        project_id: &str,
        paths: &[String],
    ) -> Result<Vec<String>> {
        rt!(self, project_id, paths => |s| s.missing_files_at(&project_id, paths).await)
    }

    async fn read_copied_file(&self, project_id: &str, path: &str) -> Result<String> {
        rt!(self, project_id, path => |s| s.read_copied_at(&project_id, path).await)
    }

    async fn put_copied_file(&self, project_id: &str, path: &str, data: &str) -> Result<()> {
        rt!(self, project_id, path, data => |s| {
            s.put_copied_at(&project_id, path, &data).await
        })
    }

    async fn copy_files_into(&self, workspace_id: &str) -> Result<()> {
        own!(self[workspace_id], workspace_id => |s| {
            s.engine.copy_files_into(&workspace_id).await.map_err(err)
        })
    }

    async fn add_project(&self, p: &Project) -> Result<Project> {
        rt!(self, p => |s| s.add_project_at(p).await)
    }

    async fn add_project_group(&self, g: &ProjectGroup) -> Result<ProjectGroup> {
        rt!(self, g => |s| {
            let mut g = g;
            if g.name.is_empty() {
                g.name = "New group".into();
            }
            if g.id.is_empty() {
                g.id = uuid::Uuid::now_v7().to_string();
            }
            if !s.store().has_project_group(&g.id) {
                g.open = true;
            }
            s.store().add_project_group(g).map_err(err)
        })
    }

    async fn clone_repository(&self, url: &str, parent: &str) -> Result<String> {
        rt!(self, url, parent => |_s| recur_git::clone(&url, &parent).await.map_err(err))
    }

    async fn delete_project(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.engine.delete_project(&id).await.map_err(err))
    }

    async fn delete_project_group(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.store().delete_project_group(&id).map_err(err))
    }

    async fn delete_scheduled_prompt(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.engine.delete_scheduled_prompt(&id).await.map_err(err))
    }

    async fn get_project(&self, id: &str) -> Result<Project> {
        rt!(self, id => |s| s.get_project_at(&id).await)
    }

    async fn import_conductor(&self) -> Result<crate::api::ConductorImport> {
        rt!(self, => |s| s.import_conductor_at().await)
    }

    async fn list_branches(&self, project_id: &str) -> Result<Vec<BranchChoice>> {
        rt!(self, project_id => |s| {
            let p = s.store().project(&project_id).ok_or_else(|| {
                Error::new(format!("project {:?} not found", project_id))
            })?;
            let def = if p.base_branch.is_empty() { "main".to_owned() } else { p.base_branch };
            // A saved default may name a deleted branch: still show it.
            Ok(list_branch_choices(&p.repo_path, &def, true).await)
        })
    }

    async fn list_branches_for_path(
        &self,
        repo_path: &str,
        preferred: &str,
    ) -> Result<Vec<BranchChoice>> {
        rt!(self, repo_path, preferred => |_s| {
            Ok(list_branch_choices(&repo_path, preferred.trim(), false).await)
        })
    }

    async fn list_directories(&self, path: &str, hidden: bool) -> Result<DirListing> {
        let path = path.to_owned();
        self.off_thread(move || list_directories(&path, hidden))
            .await
    }

    async fn list_project_groups(&self) -> Result<Vec<ProjectGroup>> {
        rt!(self, => |s| Ok(s.store().project_groups().unwrap_or_default()))
    }

    async fn list_projects(&self) -> Result<Vec<Project>> {
        rt!(self, => |s| Ok(s.list_projects_sync().await))
    }

    async fn list_scheduled_prompts(&self, project_id: &str) -> Result<Vec<ScheduledPrompt>> {
        rt!(self, project_id => |s| {
            let all = s.store().scheduled_prompts().map_err(err)?;
            Ok(all
                .into_iter()
                .filter(|p| project_id.is_empty() || p.project_id == project_id)
                .map(|mut p| {
                    p.watch_status = s.engine.watch_status(&p.id);
                    p
                })
                .collect())
        })
    }

    async fn pause_scheduled_prompt(&self, id: &str, paused: bool) -> Result<()> {
        rt!(self, id, paused => |s| s.engine.pause_scheduled_prompt(&id, paused).await.map_err(err))
    }

    async fn preview_copy_files(
        &self,
        project_id: &str,
        patterns: &str,
    ) -> Result<CopyFilesPreview> {
        rt!(self, project_id, patterns => |s| Ok(s.preview_copy_files_at(&project_id, patterns).await))
    }

    async fn preview_scheduled_prompt(&self, p: &ScheduledPrompt) -> Result<Vec<i64>> {
        preview_scheduled_prompt(p, chrono::Utc::now())
    }

    async fn reorder_project_groups(&self, ids: &[String]) -> Result<()> {
        rt!(self, ids => |s| s.store().reorder_project_groups(&ids).map_err(err))
    }

    async fn reorder_projects(&self, ids: &[String]) -> Result<()> {
        rt!(self, ids => |s| s.store().reorder_projects(&ids).map_err(err))
    }

    async fn run_scheduled_prompt_now(&self, id: &str) -> Result<String> {
        rt!(self, id => |s| s.engine.run_scheduled_prompt_now(&id).await.map_err(err))
    }

    async fn save_scheduled_prompt(&self, p: &ScheduledPrompt) -> Result<ScheduledPrompt> {
        rt!(self, p => |s| s.save_scheduled_prompt_at(p).await)
    }

    async fn set_project_group(&self, project_id: &str, group_id: &str) -> Result<Project> {
        rt!(self, project_id, group_id => |s| {
            let mut p = s.store().project(&project_id).ok_or_else(|| {
                Error::new(format!("project {:?} not found", project_id))
            })?;
            s.check_group(&group_id)?;
            p.group_id = group_id;
            let saved = s.store().update_project_run_config(p).map_err(err)?;
            Ok(s.computed(saved).await)
        })
    }

    async fn suggest_base_branch(&self, repo_path: &str) -> Result<String> {
        rt!(self, repo_path => |_s| Ok(suggest_base_branch(&repo_path).await))
    }

    async fn update_project_group(&self, g: &ProjectGroup) -> Result<ProjectGroup> {
        rt!(self, g => |s| {
            if g.name.trim().is_empty() {
                return Err(Error::new("group name is required"));
            }
            s.store().update_project_group(g).map_err(err)
        })
    }

    async fn update_project_run_config(&self, p: &Project) -> Result<Project> {
        rt!(self, p => |s| {
            s.check_group(&p.group_id)?;
            let saved = s.store().update_project_run_config(p).map_err(err)?;
            Ok(s.computed(saved).await)
        })
    }
}
