//! A workspace coming in. Everything but its rows is put in place while it is still hidden:
//! parts and what is known about it in `<data>/incoming/<workspace>/`, its worktree and files.
//! Nothing reads the rows until [`Engine::activate_workspace`] inserts them with the new owner in
//! one transaction, so a workspace that is not active yet is in no list, and a crash leaves
//! either nothing of it or all of it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_domain::{
    Project, SAVE_FORMAT, SaveCode, SaveImport, SaveManifest, SavePart, SavePartLeft, UserQuestion,
    Workspace, WorkspaceRelease,
};
use recur_git::{CodeState, IndexFlags, Restored};
use recur_store::ImportTarget;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use super::take::{
    EDITOR_PART, QUESTIONS_PART, Tokens, decode_paths, io_err, is_sha, private_dir, safe_id,
    write_private,
};
use crate::Engine;
use crate::bus::{EngineEvent, WorkspaceRef};
use crate::core::{EngineError, Result};
use crate::workspace::hooks::HookKind;

/// What is known of an import, beside its parts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct State {
    project_id: String,
    manifest: SaveManifest,
    worktree: String,
    port: i64,
    /// The worktree is being made: whatever is there is this import's.
    placing: bool,
    /// The worktree was made by this import, and what is in it.
    restored: bool,
    placed: SaveCode,
    created_branch: bool,
    moved_from: String,
    created_base: bool,
    set_up: bool,
    /// The digest the worktree and the files are of.
    prepared: String,
}

/// How often a piece looks whether the one before it is here.
const OUT_OF_ORDER: u32 = 40;

/// A chunk of rows is at most one row over 1 MB.
const MAX_ROWS: u64 = 256 << 20;

/// Whether a part's name is a file below the workspace's folder, and which.
fn file_part(name: &str) -> Option<&str> {
    name.strip_prefix("file/").filter(|rel| {
        rel.split('/').all(safe_id)
            && ["artifacts/", "attachments/", "screenshots/", "cli/"]
                .iter()
                .any(|f| rel.starts_with(f))
    })
}

impl Engine {
    fn incoming_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("incoming").join(id)
    }

    fn import_state(&self, id: &str) -> Result<State> {
        if !safe_id(id) {
            return Err("not a workspace".into());
        }
        let raw = std::fs::read(self.incoming_dir(id).join("import.json"))
            .map_err(|_| EngineError(format!("workspace {id:?} is not being imported")))?;
        serde_json::from_slice(&raw).map_err(io_err)
    }

    fn write_import(&self, id: &str, s: &State) -> Result<()> {
        let dir = self.incoming_dir(id);
        let tmp = dir.join("import.json.new");
        write_private(&tmp, &serde_json::to_vec(s).map_err(io_err)?).map_err(io_err)?;
        std::fs::rename(&tmp, dir.join("import.json")).map_err(io_err)
    }

    /// Starts importing a save, or goes on with a newer one of the same workspace: parts that
    /// are here stay.
    pub async fn begin_import(&self, project_id: &str, m: &SaveManifest) -> Result<SaveImport> {
        let id = m.workspace_id.as_str();
        if m.format > SAVE_FORMAT || m.schema > recur_store::latest_schema_version() {
            return Err(
                "this save was made by a newer Recur: update Recur on this machine first".into(),
            );
        }
        check_manifest(m)?;
        if !recur_domain::is_permanent(id) {
            return Err("not a workspace that moves".into());
        }
        let proj = self.import_project(project_id)?;
        self.import_allowed(m)?;
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        private_dir(&self.incoming_dir(id).join("parts")).map_err(io_err)?;
        let mut s = self.import_state(id).unwrap_or_default();
        if s.restored && s.project_id != project_id {
            return Err("the workspace is being imported into another project".into());
        }
        s.project_id = project_id.to_owned();
        s.manifest = m.clone();
        self.write_import(id, &s)?;
        self.import_status(&s, &proj).await
    }

    fn import_project(&self, project_id: &str) -> Result<Project> {
        let proj = self
            .store
            .project(project_id)
            .ok_or_else(|| EngineError(format!("project {project_id:?} not found")))?;
        if proj.repo_path.is_empty() {
            return Err(EngineError(format!(
                "project {project_id:?} has no repository"
            )));
        }
        Ok(proj)
    }

    fn import_allowed(&self, m: &SaveManifest) -> Result<()> {
        let id = m.workspace_id.as_str();
        let owner = self.store.owner(id);
        // Where case does not count, their folders would be one.
        let same = |w: &Workspace| w.id != id && w.id.eq_ignore_ascii_case(id);
        if self.store.workspaces().iter().any(same) {
            return Err("this machine has a workspace with that name".into());
        }
        if self.store.workspace(id).is_some() {
            return Err(match owner.and_then(|o| o.released) {
                Some(_) => {
                    "this machine still has an older copy of the workspace: discard it first"
                }
                None => "this machine has the workspace already",
            }
            .into());
        }
        Ok(())
    }

    async fn import_status(&self, s: &State, proj: &Project) -> Result<SaveImport> {
        let parts = self.incoming_dir(&s.manifest.workspace_id).join("parts");
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for p in s.manifest.parts.iter().chain(&s.manifest.code.bundle) {
            if !seen.insert(&p.sha256) || parts.join(&p.sha256).is_file() {
                continue;
            }
            let half = parts.join(format!("{}.part", p.sha256));
            missing.push(SavePartLeft {
                sha256: p.sha256.clone(),
                size: p.size,
                received: half_received(&half, p.size),
            });
        }
        Ok(SaveImport {
            workspace_id: s.manifest.workspace_id.clone(),
            digest: s.manifest.digest.clone(),
            missing,
            commits: recur_git::known_tips(&proj.repo_path)
                .await
                .map_err(io_err)?,
            prepared: !s.prepared.is_empty() && s.prepared == s.manifest.digest,
        })
    }

    fn import_ids(&self) -> Vec<String> {
        std::fs::read_dir(self.data_dir.join("incoming"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect()
    }

    pub async fn list_imports(&self) -> Result<Vec<SaveImport>> {
        let mut out = Vec::new();
        for id in self.import_ids() {
            let Ok(s) = self.import_state(&id) else {
                continue;
            };
            if let Ok(p) = self.import_project(&s.project_id) {
                out.push(self.import_status(&s, &p).await?);
            }
        }
        out.sort_by(|a, b| a.workspace_id.cmp(&b.workspace_id));
        Ok(out)
    }

    /// Adds a piece of a part at `offset` and answers how much of it is here. A piece that is
    /// here already changes nothing.
    pub async fn put_save_part(
        &self,
        id: &str,
        sha256: &str,
        offset: i64,
        data: &str,
    ) -> Result<i64> {
        let s = self.import_state(id)?;
        let part = s
            .manifest
            .parts
            .iter()
            .chain(&s.manifest.code.bundle)
            .find(|p| p.sha256 == sha256)
            .ok_or("not a part of this save")?
            .clone();
        let dir = self.incoming_dir(id).join("parts");
        // Pieces are sent several at once, and may be read in another order.
        let half = dir.join(format!("{sha256}.part"));
        for _ in 0..OUT_OF_ORDER {
            if std::fs::metadata(&half).map_or(0, |m| m.len() as i64) >= offset
                || dir.join(sha256).is_file()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        let data = data.to_owned();
        tokio::task::spawn_blocking(move || put_piece(&dir, &part, offset, &data))
            .await
            .map_err(io_err)?
    }

    /// Puts the imported code and files in place and, the first time, sets the project up in it.
    /// The workspace stays hidden. Asking again goes on where it stopped.
    pub async fn prepare_import(&self, id: &str) -> Result<SaveImport> {
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        let mut s = self.import_state(id)?;
        let proj = self.import_project(&s.project_id)?;
        self.import_allowed(&s.manifest)?;
        let status = self.import_status(&s, &proj).await?;
        if status.prepared {
            return Ok(status);
        }
        if let Some(p) = status.missing.first() {
            return Err(EngineError(format!(
                "{} parts of the save are missing ({} …)",
                status.missing.len(),
                &p.sha256[..8]
            )));
        }
        let parts = self.incoming_dir(id).join("parts");
        let code = code_state(&s.manifest.code)?;
        s.prepared.clear();

        if let Some(b) = &s.manifest.code.bundle {
            recur_git::unbundle(&proj.repo_path, &parts.join(&b.sha256))
                .await
                .map_err(|e| EngineError(format!("the code did not arrive: {e}")))?;
        }
        let checkpoints = checkpoints(&s.manifest, &|_| parts.clone())?;
        let mut tips = vec![code.worktree.clone()];
        if !code.base.is_empty() {
            tips.push(code.base.clone());
        }
        tips.extend(checkpoints.into_iter().map(|(_, oid)| oid));
        recur_git::complete(&proj.repo_path, &tips)
            .await
            .map_err(|e| {
                EngineError(format!(
                    "the code did not arrive whole: send it again ({e})"
                ))
            })?;
        if s.restored && s.placed.branch != s.manifest.code.branch {
            // Another branch is checked against what is here as the first one was.
            self.undo_restore(&s, &proj.repo_path).await?;
            s = State {
                project_id: s.project_id,
                manifest: s.manifest,
                ..State::default()
            };
            self.write_import(id, &s)?;
        }
        if !s.restored {
            if s.placing {
                // A crash of an earlier try.
                self.remove_left(&proj.repo_path, &s.worktree).await?;
            }
            let _id = self.id_mu.lock().await;
            s.worktree = self.free_worktree_path(id, &proj.repo_path).await?;
            s.port = recur_project::runconfig::free_port()
                .map(i64::from)
                .map_err(io_err)?;
            s.placing = true;
            self.write_import(id, &s)?;
        }
        self.fault("prepare:restore").await;
        let done = recur_git::restore(recur_git::Restore {
            repo: &proj.repo_path,
            worktree: &s.worktree,
            workspace_id: id,
            base_branch: &s.manifest.code.base_branch,
            state: &code,
        })
        .await;
        s.placing = false;
        let done = match done {
            Ok(d) => d,
            Err(e) => {
                self.write_import(id, &s)?;
                return Err(EngineError(format!("the code cannot be put here: {e}")));
            }
        };
        s.restored = true;
        let before = std::mem::replace(&mut s.placed, s.manifest.code.clone());
        if s.created_base {
            s.placed.base = before.base;
        }
        s.created_branch |= done.created_branch;
        s.created_base |= done.created_base;
        if s.moved_from.is_empty() {
            s.moved_from = done.moved_from;
        }
        self.write_import(id, &s)?;
        self.fault("prepare:restored").await;
        self.put_checkpoints(&proj.repo_path, id, &s.manifest, &parts, &HashMap::new())
            .await?;
        let (data, m, dir) = (self.data_dir.clone(), s.manifest.clone(), parts.clone());
        let tokens = Tokens::new(&self.data_dir, &s.worktree, id, true);
        tokio::task::spawn_blocking(move || put_files(&data, &m, &dir, &tokens))
            .await
            .map_err(io_err)??;
        // What does not fit is found while its source still owns the workspace.
        self.import_rows(&s, s.manifest.generation, false)
            .await
            .map_err(|e| EngineError(format!("the save does not fit here: {e}")))?;
        if !s.set_up {
            self.set_up_import(&s, &proj).await?;
            s.set_up = true;
        }
        s.prepared = s.manifest.digest.clone();
        self.write_import(id, &s)?;
        self.fault("prepare:done").await;
        self.import_status(&s, &proj).await
    }

    async fn undo_restore(&self, s: &State, repo: &str) -> Result<()> {
        let done = Restored {
            created_branch: s.created_branch,
            moved_from: s.moved_from.clone(),
            created_base: s.created_base,
        };
        let code = code_state(&s.placed)?;
        let base = &s.placed.base_branch;
        recur_git::unrestore(repo, &s.worktree, &code, base, &done).await;
        Ok(())
    }

    /// The workspace's managed path, or one beside it when something is there or will be.
    async fn free_worktree_path(&self, id: &str, repo: &str) -> Result<String> {
        let base = format!(
            "{}/{}",
            self.worktree_root.trim_end_matches('/'),
            recur_git::worktree_rel_path(id)
        );
        let mut taken: HashSet<String> = self
            .store
            .workspaces()
            .into_iter()
            .map(|w| w.worktree_path)
            .collect();
        for other in self.import_ids().into_iter().filter(|i| i != id) {
            taken.extend(self.import_state(&other).map(|s| s.worktree));
        }
        if !taken.contains(&base) && recur_git::is_left(repo, &base, id).await {
            // By a crash of removing a copy: no workspace names it.
            self.remove_left(repo, &base).await?;
        }
        let mut path = base.clone();
        let mut n = 2;
        while taken.contains(&path) || std::fs::symlink_metadata(&path).is_ok() {
            path = format!("{base}-{n}");
            n += 1;
        }
        Ok(path)
    }

    async fn remove_left(&self, repo: &str, worktree: &str) -> Result<()> {
        let _ = self.plain_git_manager(repo).remove(worktree).await;
        std::fs::remove_dir_all(worktree)
            .or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            })
            .map_err(io_err)
    }

    async fn set_up_import(&self, s: &State, proj: &Project) -> Result<()> {
        let cancel = CancellationToken::new();
        self.copy_project_files(&cancel, proj, &s.worktree)
            .await
            .map_err(|e| EngineError(format!("copy files: {e}")))?;
        let ws = Workspace {
            id: s.manifest.workspace_id.clone(),
            project_id: proj.id.clone(),
            worktree_path: s.worktree.clone(),
            branch: s.manifest.code.branch.clone(),
            base_branch: s.manifest.code.base_branch.clone(),
            port: s.port,
            ..Workspace::default()
        };
        self.run_project_hook(&proj.setup_cmd, &ws, proj, HookKind::Incoming)
            .await
            .map_err(|e| EngineError(format!("setup command failed: {e}")))
    }

    async fn put_checkpoints(
        &self,
        repo: &str,
        id: &str,
        m: &SaveManifest,
        parts: &Path,
        ids: &HashMap<String, String>,
    ) -> Result<()> {
        let prefix = format!("{}{id}/", recur_git::CHECKPOINT_REF_PREFIX);
        let want: BTreeMap<String, String> = checkpoints(m, &|_| parts.to_owned())?
            .into_iter()
            .map(|(name, oid)| (format!("{prefix}{}", new_ids(&name, ids)), oid))
            .collect();
        let mut set: Vec<(String, String)> = recur_git::refs_below(repo, &prefix)
            .await
            .map_err(io_err)?
            .into_iter()
            .filter(|(r, _)| !want.contains_key(r))
            .map(|(r, _)| (r, String::new()))
            .collect();
        set.extend(want);
        recur_git::update_refs(repo, &set).await.map_err(io_err)
    }

    /// Makes the imported workspace this machine's, which it needs the last owner's release for.
    /// Asking again answers the same; a release of an older generation is refused.
    pub async fn activate_workspace(&self, r: &WorkspaceRelease) -> Result<Workspace> {
        let id = r.workspace_id.as_str();
        if !safe_id(id) {
            return Err("not a workspace".into());
        }
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        let owner = self.store.owner(id).unwrap_or_default();
        if owner.generation == r.generation
            && owner.released.is_none()
            && let Some(ws) = self.store.load_workspace(id).map_err(io_err)?
        {
            // A crash right after the rows were in: a start recovered everything else.
            if let Ok(s) = self.import_state(id) {
                for q in self.imported_questions(&s) {
                    self.park_imported(q);
                }
            }
            self.finish_import(id);
            return Ok(ws);
        }
        if owner.generation >= r.generation {
            return Err(EngineError(recur_domain::generation_is_over(r.generation)));
        }
        let s = self.import_state(id)?;
        self.import_allowed(&s.manifest)?;
        let m = &s.manifest;
        if s.prepared.is_empty() || s.prepared != m.digest {
            return Err("the workspace is not prepared here".into());
        }
        if m.digest != r.digest {
            return Err("what was released is not the save that is prepared here".into());
        }
        let follows = if r.recovered {
            r.generation > m.generation
        } else {
            r.generation == m.generation + 1
        };
        if !follows {
            return Err(EngineError(format!(
                "generation {} does not follow the save's {}",
                r.generation, m.generation
            )));
        }
        self.import_project(&s.project_id)?;
        self.fault("activate:before").await;
        let ws = self.import_rows(&s, r.generation, true).await?;
        let ws = ws.ok_or("the imported workspace is gone")?;
        self.restore_cli_sessions(id);
        self.fault("activate:after").await;
        let questions = self.imported_questions(&s);
        self.finish_import(id);
        self.welcome(&ws, questions).await;
        Ok(self.store.workspace(id).unwrap_or(ws))
    }

    /// Inserts the rows with this machine as their owner, or only finds out whether that works.
    async fn import_rows(
        &self,
        s: &State,
        generation: i64,
        insert: bool,
    ) -> Result<Option<Workspace>> {
        let m = s.manifest.clone();
        let target = ImportTarget {
            workspace_id: m.workspace_id.clone(),
            project_id: s.project_id.clone(),
            worktree_path: s.worktree.clone(),
            port: s.port,
            generation,
            digest: m.digest.clone(),
        };
        let parts = self.incoming_dir(&m.workspace_id).join("parts");
        let eng = self.arc();
        tokio::task::spawn_blocking(move || {
            let tokens = Tokens::new(
                &eng.data_dir,
                &target.worktree_path,
                &target.workspace_id,
                true,
            );
            let by_name: HashMap<&str, &SavePart> =
                m.parts.iter().map(|p| (p.name.as_str(), p)).collect();
            let names: Vec<String> = m.parts.iter().map(|p| p.name.clone()).collect();
            let read = |n: &str| {
                let part = by_name
                    .get(n)
                    .ok_or_else(|| recur_store::Error::Msg(format!("no part {n:?}")))?;
                read_rows(&parts, part)
                    .map(|t| tokens.back(&t))
                    .map_err(|e| recur_store::Error::Msg(e.0))
            };
            match insert {
                true => eng.store.import_workspace(&target, &names, &read).map(Some),
                false => eng
                    .store
                    .check_import(&target, &names, &read)
                    .map(|()| None),
            }
        })
        .await
        .map_err(io_err)?
        .map_err(io_err)
    }

    /// The rows of a take as another workspace on this machine, in the worktree they are of.
    pub(super) async fn import_copy(
        &self,
        ws: &Workspace,
        id: &str,
        m: &SaveManifest,
    ) -> Result<()> {
        let takes = std::fs::read_dir(self.outgoing_dir(&ws.id)).map_err(io_err)?;
        let parts = takes
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .max()
            .ok_or("the copy was not taken")?;
        let target = ImportTarget {
            workspace_id: id.to_owned(),
            project_id: ws.project_id.clone(),
            worktree_path: ws.worktree_path.clone(),
            port: recur_project::runconfig::free_port()
                .map(i64::from)
                .map_err(io_err)?,
            generation: 0,
            digest: String::new(),
        };
        let repo = self
            .store
            .project(&ws.project_id)
            .map(|p| p.repo_path)
            .unwrap_or_default();
        let mut own = m.clone();
        own.workspace_id = id.to_owned();
        let ids = Arc::new(row_ids(m, &parts)?);
        self.put_checkpoints(&repo, id, &own, &parts, &ids).await?;
        let eng = self.arc();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let tokens = Tokens::new(
                &eng.data_dir,
                &target.worktree_path,
                &own.workspace_id,
                true,
            );
            put_files(&eng.data_dir, &own, &parts, &tokens)?;
            let names: Vec<String> = own.parts.iter().map(|p| p.name.clone()).collect();
            let names: Vec<String> = names.iter().map(|n| new_ids(n, &ids)).collect();
            let by_name: HashMap<String, &SavePart> = own
                .parts
                .iter()
                .map(|p| (new_ids(&p.name, &ids), p))
                .collect();
            eng.store
                .import_workspace(&target, &names, &|n| {
                    let part = by_name
                        .get(n)
                        .ok_or_else(|| recur_store::Error::Msg(format!("no part {n:?}")))?;
                    let text = read_rows(&parts, part).map_err(|e| recur_store::Error::Msg(e.0))?;
                    // The calls and pull requests are the moved workspace's.
                    let text: String = text
                        .lines()
                        .filter(|l| !n.starts_with("prs/") || l.contains("\"source\":\"local\""))
                        .flat_map(|l| [without_calls(l, n), "\n".into()])
                        .collect();
                    Ok(tokens.back(&new_ids(&text, &ids)))
                })
                .map(drop)
                .map_err(io_err)
        })
        .await
        .map_err(io_err)?
    }

    fn imported_questions(&self, s: &State) -> Vec<UserQuestion> {
        let m = &s.manifest;
        let tokens = Tokens::new(&self.data_dir, &s.worktree, &m.workspace_id, true);
        let parts = self.incoming_dir(&m.workspace_id).join("parts");
        m.parts
            .iter()
            .find(|p| p.name == QUESTIONS_PART)
            .and_then(|p| read_rows(&parts, p).ok())
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str(&tokens.back(l)).ok())
                    .map(|q| UserQuestion {
                        workspace_id: m.workspace_id.clone(),
                        ..q
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The workspace is this machine's now: what was cut short where it came from goes on.
    async fn welcome(&self, ws: &Workspace, questions: Vec<UserQuestion>) {
        for q in questions {
            self.park_imported(q);
        }
        self.recover_workspace(&ws.id);
        self.sync_chat_inbox();
        if let Some(w) = self.store.workspace(&ws.id) {
            self.publish_loop_updated(&w.id, w.state.clone(), &w.phase, w.iteration);
            self.link_workspace_to_matching_prs(&w).await;
        }
        self.publish_inbox_updated();
        self.publish_resource();
        self.mark_save(&ws.id, "change");
        // A child and its parent come one after the other.
        self.rearm_chat_children().await;
        let (e, id) = (self.arc(), ws.id.clone());
        tokio::spawn(async move { e.auto_resume_workspace(&id).await });
    }

    fn finish_import(&self, id: &str) {
        let _ = std::fs::remove_dir_all(self.incoming_dir(id));
    }

    /// Gives up an import and undoes what it put here. One that was activated stays.
    pub async fn drop_import(&self, id: &str) -> Result<()> {
        if !safe_id(id) {
            return Err("not a workspace".into());
        }
        let lock = self.save_lock(id);
        let _one = lock.lock().await;
        let Ok(s) = self.import_state(id) else {
            self.finish_import(id);
            return Ok(());
        };
        if self.store.workspace(id).is_none() {
            if let Some(p) = self.store.project(&s.project_id) {
                if s.restored || s.placing {
                    self.undo_restore(&s, &p.repo_path).await?;
                }
                self.prune_checkpoints(&p.repo_path, id).await;
                let prefix = format!("{}{id}/", recur_git::SAVE_REF_PREFIX);
                let gone: Vec<_> = recur_git::refs_below(&p.repo_path, &prefix)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(r, _)| !r.ends_with("/left"))
                    .map(|(r, _)| (r, String::new()))
                    .collect();
                let _ = recur_git::update_refs(&p.repo_path, &gone).await;
            }
            let _ = std::fs::remove_dir_all(self.data_dir.join("workspaces").join(id));
            self.bus
                .publish(EngineEvent::WorkspaceDeleted(WorkspaceRef::new(id)));
        }
        self.finish_import(id);
        Ok(())
    }
}

/// How much of a part is in its half. One that was killed before it had its name is not there
/// until its last byte comes again.
pub(super) fn half_received(half: &Path, size: i64) -> i64 {
    let here = std::fs::metadata(half).map_or(0, |m| m.len() as i64);
    here.min(size - 1).max(0)
}

/// Adds a piece of a part, in base64, to `<dir>/<sha256>`, and answers how much of it is here.
pub fn put_piece(dir: &Path, part: &SavePart, offset: i64, data: &str) -> Result<i64> {
    let whole = dir.join(&part.sha256);
    if whole.is_file() {
        return Ok(part.size);
    }
    let bytes = STANDARD.decode(data).map_err(io_err)?;
    let half = dir.join(format!("{}.part", part.sha256));
    let here = std::fs::metadata(&half).map_or(0, |m| m.len() as i64);
    if here > 0 && here == part.size {
        finish_part(&half, &whole, &part.sha256)?;
        return Ok(here);
    }
    if offset != here {
        return Ok(here);
    }
    if here + bytes.len() as i64 > part.size {
        return Err("the part is larger than the save says".into());
    }
    let append = || -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&half)?;
        f.write_all(&bytes)
    };
    if let Err(e) = append() {
        // A full disk may have taken some of it.
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&half) {
            let _ = f.set_len(here as u64);
        }
        return Err(io_err(e));
    }
    let here = here + bytes.len() as i64;
    if here == part.size {
        finish_part(&half, &whole, &part.sha256)?;
    }
    Ok(here)
}

/// A file as a part, named by its hash beside where it is.
pub fn part_of(file: &Path, name: &str) -> Result<SavePart> {
    let size = std::fs::metadata(file).map_err(io_err)?.len() as i64;
    let sha256 = hash(&mut std::fs::File::open(file).map_err(io_err)?).map_err(io_err)?;
    let whole = file.with_file_name(&sha256);
    std::fs::rename(file, whole).map_err(io_err)?;
    Ok(SavePart {
        name: name.to_owned(),
        sha256,
        size,
    })
}

/// Checks a whole part and gives it its name.
pub(crate) fn finish_part(half: &Path, whole: &Path, sha256: &str) -> Result<()> {
    let mut f = std::fs::File::open(half).map_err(io_err)?;
    f.seek(SeekFrom::Start(0)).map_err(io_err)?;
    if hash(&mut f).map_err(io_err)? != sha256 {
        let _ = std::fs::remove_file(half);
        return Err("a part arrived damaged: send it again".into());
    }
    f.sync_all().map_err(io_err)?;
    std::fs::rename(half, whole).map_err(io_err)
}

pub(crate) fn hash(f: &mut std::fs::File) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(recur_base::hex(h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

/// A part's JSON lines, checked again: it may have been here a while.
pub(crate) fn read_rows(parts: &Path, p: &SavePart) -> Result<String> {
    let bytes = std::fs::read(parts.join(&p.sha256)).map_err(io_err)?;
    if recur_base::hex(Sha256::digest(&bytes)) != p.sha256 {
        return Err(EngineError(format!("part {:?} is damaged", p.name)));
    }
    let mut raw = String::new();
    flate2::read::GzDecoder::new(bytes.as_slice())
        .take(MAX_ROWS + 1)
        .read_to_string(&mut raw)
        .map_err(io_err)?;
    if raw.len() as u64 > MAX_ROWS {
        return Err(EngineError(format!("part {:?} is too large", p.name)));
    }
    Ok(raw)
}

/// Whether what a manifest names can be names of files, refs and objects.
pub(super) fn check_manifest(m: &SaveManifest) -> Result<()> {
    let id = &m.workspace_id;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    if !id.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !id.bytes().all(plain)
        || id.contains("..")
        || m.code.worktree.is_empty()
        || !(0..i64::MAX / 2).contains(&m.generation)
    {
        return Err("not a workspace".into());
    }
    let mut names = HashSet::new();
    for p in m.parts.iter().chain(&m.code.bundle) {
        let ok = is_sha(&p.sha256)
            && p.size >= 0
            && names.insert(p.name.as_str())
            && (!p.name.starts_with("file/") || file_part(&p.name).is_some());
        if !ok {
            return Err(EngineError(format!("the save has a bad part {:?}", p.name)));
        }
    }
    code_state(&m.code).map(drop)
}

fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The checkpoints of a save by name, read from where `dir` has their part.
pub(super) fn checkpoints(
    m: &SaveManifest,
    dir: &dyn Fn(&SavePart) -> PathBuf,
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for p in &m.parts {
        if !p.name.starts_with("checkpoints/") {
            continue;
        }
        for l in read_rows(&dir(p), p)?.lines() {
            match l.split_once(' ') {
                Some((oid, name)) if is_oid(oid) && !name.contains([' ', '\t']) => {
                    out.push((name.to_owned(), oid.to_owned()));
                }
                _ => return Err(EngineError(format!("the save has a bad part {:?}", p.name))),
            }
        }
    }
    Ok(out)
}

pub(super) fn code_state(c: &SaveCode) -> Result<CodeState> {
    if [&c.head, &c.index, &c.worktree, &c.base]
        .iter()
        .any(|s| !s.is_empty() && !is_oid(s))
        || c.branch.starts_with('-')
        || c.base_branch.starts_with('-')
        || c.upstream.starts_with('-')
    {
        return Err("the save's code is not readable".into());
    }
    Ok(CodeState {
        object_format: c.object_format.clone(),
        branch: c.branch.clone(),
        head: c.head.clone(),
        index: c.index.clone(),
        worktree: c.worktree.clone(),
        base: c.base.clone(),
        upstream: c.upstream.clone(),
        flags: IndexFlags {
            intent_to_add: decode_paths(&c.intent_to_add)?,
            assume_unchanged: decode_paths(&c.assume_unchanged)?,
            skip_worktree: decode_paths(&c.skip_worktree)?,
        },
    })
}

/// The workspace's folder as the save has it.
pub(super) fn put_files(
    data: &Path,
    m: &SaveManifest,
    parts: &Path,
    tokens: &Tokens,
) -> Result<()> {
    let folder = data.join("workspaces").join(&m.workspace_id);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).map_err(io_err)?;
    for p in &m.parts {
        if let Some(rel) = file_part(&p.name) {
            let to = folder.join(rel);
            if let Some(d) = to.parent() {
                std::fs::create_dir_all(d).map_err(io_err)?;
            }
            let from = parts.join(&p.sha256);
            let mut f = std::fs::File::open(&from).map_err(io_err)?;
            if hash(&mut f).map_err(io_err)? != p.sha256 {
                return Err(EngineError(format!("part {:?} is damaged", p.name)));
            }
            std::fs::copy(&from, &to).map_err(io_err)?;
        } else if p.name == EDITOR_PART {
            let text = tokens.back(&read_rows(parts, p)?);
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(text.as_bytes()).map_err(io_err)?;
            write_private(
                &folder.join("editor-session.json.gz"),
                &gz.finish().map_err(io_err)?,
            )
            .map_err(io_err)?;
        }
    }
    Ok(())
}

/// A new id with the time of a UUIDv7: its rows sort by it.
fn another_id(id: &str) -> String {
    let mut b = *uuid::Uuid::new_v4().as_bytes();
    if let Ok(u) = uuid::Uuid::parse_str(id) {
        b[..8].copy_from_slice(&u.as_bytes()[..8]);
    }
    uuid::Uuid::from_bytes(b).to_string()
}

/// The ids of a take's rows that are unique in a database, each with a new one.
fn row_ids(m: &SaveManifest, parts: &Path) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    let mut add = |v: &serde_json::Value| {
        if let Some(id) = v["id"].as_str() {
            out.entry(id.to_owned()).or_insert_with(|| another_id(id));
        }
    };
    for p in &m.parts {
        let kind = p.name.split('/').next().unwrap_or_default();
        if !matches!(
            kind,
            "sessions"
                | "session_context"
                | "chat"
                | "findings"
                | "finding_notes"
                | "workspace_merge"
        ) {
            continue;
        }
        for l in read_rows(parts, p)?.lines() {
            let v: serde_json::Value = serde_json::from_str(l).map_err(io_err)?;
            add(&v);
            add(&v["message"]);
            v["content"]
                .as_array()
                .into_iter()
                .flatten()
                .for_each(&mut add);
        }
    }
    Ok(out)
}

/// Text with each of `ids` replaced by its new one.
fn new_ids(text: &str, ids: &HashMap<String, String>) -> String {
    if ids.is_empty() {
        return text.to_owned();
    }
    // The ids are UUIDs, or what older versions wrote; all are words of these characters.
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let len = rest.find(|c| !word(c)).unwrap_or(rest.len());
        if len == 0 {
            let c = rest.chars().next().unwrap_or_default();
            out.push(c);
            at += c.len_utf8();
            continue;
        }
        let w = &rest[..len];
        out.push_str(ids.get(w).map_or(w, String::as_str));
        at += len;
    }
    out
}

/// A chat line without its Insights rows.
fn without_calls(line: &str, part: &str) -> String {
    if !part.starts_with("chat/") {
        return line.to_owned();
    }
    let mut v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    v["tools"] = serde_json::Value::Array(Vec::new());
    v.to_string()
}
