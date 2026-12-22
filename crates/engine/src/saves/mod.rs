//! Saves and single ownership (`docs/places.md`): who may change a workspace, quiescing and
//! releasing it, and what comes back.
//!
//! Every change to a workspace goes through [`Engine::change`] (a service call or an operation
//! of the engine) or [`Engine::agent_turn`] (an agent). Both count under one lock with the
//! holds, so once [`Engine::quiesce_workspace`] has seen the count at zero nothing starts again
//! until the hold ends, and a release cannot race a turn.

mod cli;
pub mod import;
pub mod store;
pub mod take;
pub mod view;

/// A file that travels in pieces, as a save's parts do.
pub use import::{part_of, put_piece};
pub use take::{is_sha, private_dir, read_piece};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use recur_domain::{
    HOLD_NONE, HOLD_RELEASING, HOLD_WAITS, Place, Refusal, Released, SAVE_OLD, SaveHave, SaveMark,
    Workspace, WorkspaceRelease,
};
use recur_store::Owner;
use tokio::time::Instant;

use crate::Engine;
use crate::bus::{EngineEvent, WorkspaceHoisted};
use crate::core::{EngineError, Result};
use crate::lifecycle::PHASE_INTERRUPTED;
use crate::loop_handle::Command;

/// A long turn marks its workspace this often.
const WORKING_MARK: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(10);

/// A workspace that refuses changes while it is moved.
struct Hold {
    id: u64,
    until: Instant,
    /// Nothing runs: a person's changes are refused too.
    full: bool,
    /// Being released: the hold does not run out.
    releasing: bool,
    /// A workflow this hold paused.
    paused_loop: bool,
}

#[derive(Default)]
struct OwnershipState {
    /// Changes and turns under way.
    busy: HashMap<String, usize>,
    holds: HashMap<String, Hold>,
    next_hold: u64,
    marks: HashMap<String, u64>,
}

/// See the module.
pub(crate) struct Ownership {
    state: Mutex<OwnershipState>,
    /// Tells the marks of this process from another's.
    epoch: String,
    /// One take per workspace at a time, and one import.
    pub(crate) serial: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Default for Ownership {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            epoch: uuid::Uuid::now_v7().simple().to_string(),
            serial: Mutex::default(),
        }
    }
}

impl From<Refusal> for EngineError {
    fn from(r: Refusal) -> Self {
        EngineError(r.to_string())
    }
}

/// A change under way: a quiesce waits for it.
pub struct Change {
    eng: Arc<Engine>,
    id: String,
    reason: &'static str,
}

impl Drop for Change {
    fn drop(&mut self) {
        {
            let mut st = self.eng.own.state.lock();
            if let Some(n) = st.busy.get_mut(&self.id) {
                *n -= 1;
                if *n == 0 {
                    st.busy.remove(&self.id);
                }
            }
        }
        if !self.reason.is_empty() {
            self.eng.mark_save(&self.id, self.reason);
        }
    }
}

impl Engine {
    /// Why the workspace may not be changed here.
    pub fn refusal(&self, id: &str) -> Option<Refusal> {
        self.refusal_in(&self.own.state.lock(), id)
    }

    fn refusal_in(&self, st: &OwnershipState, id: &str) -> Option<Refusal> {
        if id.is_empty() {
            return None;
        }
        if let Some(r) = self.store.owner(id).and_then(|o| o.released) {
            return Some(Refusal::Moved(r));
        }
        st.holds.contains_key(id).then_some(Refusal::Moving)
    }

    pub fn check_owner(&self, id: &str) -> Result<()> {
        self.refusal(id).map_or(Ok(()), |r| Err(r.into()))
    }

    /// [`Engine::check_owner`] for what may end a turn a move waits for.
    pub fn check_not_released(&self, id: &str) -> Result<()> {
        match self.refusal(id) {
            Some(r @ Refusal::Moved(_)) => Err(r.into()),
            _ => Ok(()),
        }
    }

    /// Starts a change of the workspace, or says why not.
    pub fn change(&self, id: &str) -> Result<Change> {
        self.count(id, "change", false).map_err(Into::into)
    }

    /// [`Engine::change`] by a person, who goes on working while a hold waits for a turn.
    pub fn edit(&self, id: &str) -> Result<Change> {
        self.count_in(id, "change", |h| !h.full).map_err(Into::into)
    }

    /// Starts an agent's turn on the workspace. A hold lets the turns of the chat or workflow it
    /// waits for go on.
    pub(crate) fn agent_turn(&self, id: &str) -> std::result::Result<Change, Refusal> {
        self.count(id, "turn", true)
    }

    fn count(
        &self,
        id: &str,
        reason: &'static str,
        within: bool,
    ) -> std::result::Result<Change, Refusal> {
        self.count_in(id, reason, |_| {
            within
                && (self.workspace_has_live_chat(id)
                    || self
                        .running_loops_on(id)
                        .iter()
                        .any(|rl| !rl.handle.is_parked()))
        })
    }

    /// `passes` says whether it may start in spite of a hold.
    fn count_in(
        &self,
        id: &str,
        reason: &'static str,
        passes: impl Fn(&Hold) -> bool,
    ) -> std::result::Result<Change, Refusal> {
        {
            let mut st = self.own.state.lock();
            match self.refusal_in(&st, id) {
                None => {}
                Some(Refusal::Moving) if st.holds.get(id).is_some_and(passes) => {}
                Some(r) => return Err(r),
            }
            if !id.is_empty() {
                *st.busy.entry(id.to_owned()).or_default() += 1;
            }
        }
        Ok(Change {
            eng: self.arc(),
            id: id.to_owned(),
            reason: if id.is_empty() { "" } else { reason },
        })
    }

    /// Marks the workspace while `fut` (a turn) runs long.
    pub(crate) async fn marked<T>(&self, id: &str, fut: impl Future<Output = T>) -> T {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return out,
                _ = tokio::time::sleep(WORKING_MARK) => self.mark_save(id, "working"),
            }
        }
    }

    /// The workspace has come further: a Manager that watches may take a save.
    pub(crate) fn mark_save(&self, id: &str, reason: &str) {
        if !self.store.workspace(id).is_some_and(|w| movable(&w)) {
            return;
        }
        let mark = {
            let mut st = self.own.state.lock();
            let n = st.marks.entry(id.to_owned()).or_default();
            *n += 1;
            *n
        };
        // A human's edits only count: a save of them is due with the next turn, or when asked.
        if reason == "change" {
            return;
        }
        self.bus.publish(EngineEvent::SaveDue(SaveMark {
            workspace_id: id.to_owned(),
            generation: self.store.owner(id).map_or(0, |o| o.generation),
            mark: format!("{}.{mark}", self.own.epoch),
            reason: reason.to_owned(),
        }));
    }

    pub(crate) fn save_mark(&self, id: &str) -> String {
        let n = self.own.state.lock().marks.get(id).copied().unwrap_or(0);
        format!("{}.{n}", self.own.epoch)
    }

    /// Every workspace a save can be taken of, and how far each has come.
    pub fn list_save_marks(&self) -> Vec<SaveMark> {
        self.store
            .workspaces()
            .into_iter()
            .filter(|w| movable(w) && w.released.is_none() && !w.worktree_path.is_empty())
            .map(|w| SaveMark {
                mark: self.save_mark(&w.id),
                workspace_id: w.id,
                generation: w.generation,
                reason: String::new(),
            })
            .collect()
    }

    /// The workspace, when it can be saved and moved from here.
    pub(crate) fn movable_workspace(&self, id: &str) -> Result<Workspace> {
        let ws = self
            .store
            .workspace(id)
            .ok_or_else(|| EngineError(format!("workspace {id:?} not found")))?;
        if ws.is_main {
            return Err("a project's main working copy stays on its machine".into());
        }
        if ws.is_pr_chat_host() {
            return Err("a pull request's chat without a workspace stays on its machine".into());
        }
        if ws.archived || self.is_deleting(id) {
            return Err("this workspace was removed".into());
        }
        if ws.worktree_path.is_empty() || self.creating_in_flight(id) {
            return Err("this workspace is still being created".into());
        }
        Ok(ws)
    }

    fn workspace_busy(&self, id: &str) -> bool {
        self.own.state.lock().busy.contains_key(id)
            || self.workspace_has_live_chat(id)
            || self
                .running_loops_on(id)
                .iter()
                .any(|rl| !rl.handle.is_parked())
            || self.chat_life_busy(id)
            || self.workspace_has_live_continue(id)
            || self.chat_resuming(id)
            || self.creating_in_flight(id)
    }

    /// A parent that works merges and messages its children, and a child that works reports.
    fn family_busy(&self, id: &str) -> bool {
        let parent = self
            .store
            .workspace(id)
            .map(|w| w.parent_id)
            .unwrap_or_default();
        (!parent.is_empty() && self.workspace_busy(&parent))
            || self
                .store
                .workspaces()
                .iter()
                .any(|w| w.parent_id == id && !w.archived && self.workspace_busy(&w.id))
    }

    /// Refuses new work on the workspace and waits for what runs: a chat's turn to end, a
    /// workflow to pause at its next checkpoint. After `wait` it says that something still runs.
    /// The hold stays until it is ended or `hold` is over, so a Manager that dies leaves the
    /// workspace usable. Asking again extends it. With `stop` what runs is stopped, as a person
    /// stops it.
    pub async fn quiesce_workspace(
        &self,
        id: &str,
        stop: bool,
        wait: Duration,
        hold: Duration,
    ) -> Result<()> {
        self.movable_workspace(id)?;
        let hold_id = {
            let mut st = self.own.state.lock();
            if let Some(r) = self.store.owner(id).and_then(|o| o.released) {
                return Err(Refusal::Moved(r).into());
            }
            st.next_hold += 1;
            let n = st.next_hold;
            let h = st.holds.entry(id.to_owned()).or_insert(Hold {
                id: n,
                until: Instant::now(),
                full: false,
                releasing: false,
                paused_loop: false,
            });
            h.until = h.until.max(Instant::now() + wait + hold);
            h.id
        };
        self.expire_hold(id, hold_id);
        if stop {
            let prefix = format!("{id}\x00");
            for (key, _) in self.live_chat_turns() {
                if let Some(code) = key.strip_prefix(&prefix) {
                    self.cancel_chat(id, code).await;
                }
            }
            for rl in self.running_loops_on(id) {
                if !rl.handle.is_parked() {
                    rl.handle.request_idle();
                    rl.cancel.cancel();
                }
            }
        }
        for rl in self.running_loops_on(id) {
            let waits = {
                let s = rl.handle.lock();
                s.paused || s.escalated
            };
            if !waits && !rl.cancel.is_cancelled() {
                if let Some(h) = self.own.state.lock().holds.get_mut(id) {
                    h.paused_loop = true;
                }
                rl.handle.send(Command::Pause);
            }
        }
        let deadline = Instant::now() + wait;
        while !self.fill_hold(id) {
            if !self.own.state.lock().holds.contains_key(id) {
                return Err("the move was called off".into());
            }
            if Instant::now() >= deadline {
                return Err(HOLD_WAITS.into());
            }
            tokio::time::sleep(POLL).await;
        }
        self.mark_paused_loop(id);
        Ok(())
    }

    /// Nothing runs any more, and from here on nothing starts.
    fn fill_hold(&self, id: &str) -> bool {
        if self.workspace_busy(id) || self.family_busy(id) {
            return false;
        }
        let mut st = self.own.state.lock();
        if st.busy.contains_key(id) {
            return false;
        }
        match st.holds.get_mut(id) {
            Some(h) => {
                h.full = true;
                true
            }
            None => false,
        }
    }

    /// A workflow the hold paused goes on by itself where the workspace goes.
    fn mark_paused_loop(&self, id: &str) {
        let paused = self
            .own
            .state
            .lock()
            .holds
            .get(id)
            .is_some_and(|h| h.paused_loop);
        if paused {
            self.store.update_workspace(id, |w| {
                if w.state == recur_domain::WorkspaceState::Paused {
                    w.phase = PHASE_INTERRUPTED.into();
                }
            });
        }
    }

    fn expire_hold(&self, id: &str, hold_id: u64) {
        let (weak, id) = (Arc::downgrade(&self.arc()), id.to_owned());
        tokio::spawn(async move {
            loop {
                let Some(e) = weak.upgrade() else { return };
                let until = match e.own.state.lock().holds.get(&id) {
                    Some(h) if h.id == hold_id && h.releasing => Instant::now() + POLL,
                    Some(h) if h.id == hold_id => h.until,
                    _ => return,
                };
                if Instant::now() >= until {
                    e.unquiesce_workspace(&id).await;
                    return;
                }
                drop(e);
                tokio::time::sleep_until(until).await;
            }
        });
    }

    /// Ends a hold: the workspace takes work again, and a workflow it paused goes on.
    pub async fn unquiesce_workspace(&self, id: &str) {
        let held = {
            let mut st = self.own.state.lock();
            match st.holds.get(id) {
                Some(h) if h.releasing => None,
                _ => st.holds.remove(id),
            }
        };
        if held.is_some_and(|h| h.paused_loop) {
            self.resume(id).await;
        }
    }

    /// Gives the workspace to `to` at `generation`, durably, if it is quiesced and still what the
    /// save with `digest` says. From then on this copy is read-only. Asking again answers the
    /// same.
    pub async fn release_workspace(
        &self,
        id: &str,
        to: &Place,
        generation: i64,
        digest: &str,
    ) -> Result<WorkspaceRelease> {
        let receipt = |digest: String| WorkspaceRelease {
            workspace_id: id.to_owned(),
            generation,
            to: to.clone(),
            digest,
            recovered: false,
        };
        if to.machine.is_empty() {
            return Err("a release names the machine it is for".into());
        }
        let current = {
            let mut st = self.own.state.lock();
            let owner = self.store.owner(id).unwrap_or_default();
            if let Some(r) = owner.released {
                if r.to.machine == to.machine && owner.generation == generation && !r.lost {
                    return Ok(receipt(owner.digest));
                }
                return Err(Refusal::Moved(r).into());
            }
            let h = st.holds.get_mut(id).ok_or(HOLD_NONE)?;
            if h.releasing {
                return Err(HOLD_RELEASING.into());
            }
            h.releasing = true;
            owner.generation
        };
        let guard = Releasing { eng: self, id };
        if generation != current + 1 {
            return Err(EngineError(format!(
                "generation {generation} does not follow {current}"
            )));
        }
        self.fault("release:checked").await;
        let now = self
            .take(id, &SaveHave::default(), take::Want::Digest)
            .await?;
        if now.digest != digest {
            return Err(SAVE_OLD.into());
        }
        if let Some(s) = now.skipped.first() {
            return Err(EngineError(format!(
                "{} cannot be moved: {}",
                s.path, s.reason
            )));
        }
        self.fault("release:before").await;
        self.store
            .set_owner(
                id,
                Owner {
                    generation,
                    released: Some(Released {
                        to: to.clone(),
                        at: chrono::Utc::now().timestamp_millis(),
                        lost: false,
                    }),
                    digest: digest.to_owned(),
                },
            )
            .map_err(|e| EngineError(e.to_string()))?;
        self.own.state.lock().holds.remove(id);
        drop(guard);
        self.fault("release:after").await;
        self.let_go(id);
        Ok(receipt(digest.to_owned()))
    }

    /// Another machine owns the workspace now: what waits on it here waits for nothing.
    fn let_go(&self, id: &str) {
        // A parked walk ends and leaves the state the save has.
        for rl in self.running_loops_on(id) {
            rl.cancel.cancel();
        }
        self.clear_ask_users_for_workspace(id);
        if let Some(w) = self.store.workspace(id) {
            self.publish_loop_updated(id, w.state.clone(), &w.phase, w.iteration);
        }
    }

    /// The workspace was recovered at `to` while this machine was away. Stops what runs; this
    /// copy is read-only. False when this machine's claim is newer.
    pub async fn supersede_workspace(&self, id: &str, to: &Place, generation: i64) -> Result<bool> {
        {
            let mut st = self.own.state.lock();
            let owner = self.store.owner(id).unwrap_or_default();
            if owner.generation >= generation {
                return Ok(owner.released.is_some());
            }
            let lost = owner.released.is_none();
            self.store
                .set_owner(
                    id,
                    Owner {
                        generation,
                        released: Some(Released {
                            to: to.clone(),
                            at: chrono::Utc::now().timestamp_millis(),
                            lost,
                        }),
                        digest: owner.digest,
                    },
                )
                .map_err(|e| EngineError(e.to_string()))?;
            st.holds.remove(id);
        }
        let prefix = format!("{id}\x00");
        for (k, turn) in self.live_chat_turns() {
            if k.starts_with(&prefix) {
                turn.mark_stopped();
                turn.cancel_token().cancel();
            }
        }
        self.drop_import(id).await?;
        self.let_go(id);
        Ok(true)
    }

    /// Ends a copy another machine's workspace left here. `keep` makes it a workspace of its own
    /// instead, with everything in it. Without `force` a copy is only removed while it is what
    /// was released.
    pub async fn discard_copy(
        &self,
        id: &str,
        generation: i64,
        keep: bool,
        force: bool,
    ) -> Result<Option<Workspace>> {
        let owner = self.store.owner(id).unwrap_or_default();
        let Some(released) = owner.released else {
            return Err("this machine owns the workspace: there is no copy to discard".into());
        };
        if owner.generation != generation {
            return Err(EngineError(format!(
                "the copy here is of generation {}",
                owner.generation
            )));
        }
        let Some(ws) = self.store.workspace(id) else {
            return Ok(None);
        };
        self.wait_idle(id).await?;
        if keep {
            return self.keep_copy(&ws).await.map(Some);
        }
        if !force {
            if released.lost {
                return Err("this copy may have work the recovered workspace does not".into());
            }
            let now = self
                .take(id, &SaveHave::default(), take::Want::Digest)
                .await?;
            // What no save carries is in no digest, and a release refuses it.
            if now.digest != owner.digest || !now.skipped.is_empty() {
                return Err("this copy changed after it was moved".into());
            }
        }
        if !self.reserve_deleting(id) {
            return Err("this workspace is being removed".into());
        }
        let done = self.remove_copy(&ws).await;
        self.release_deleting(id);
        done.map(|()| None)
    }

    async fn wait_idle(&self, id: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.workspace_busy(id) {
            if Instant::now() >= deadline {
                return Err("the workspace is still busy".into());
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(())
    }

    /// The rows go first: a crash leaves a worktree nothing names, which a later import of the
    /// same workspace replaces.
    async fn remove_copy(&self, ws: &Workspace) -> Result<()> {
        self.fault("discard:before").await;
        let shared = self.shares_worktree(ws).is_some();
        if !shared && let Err(e) = recur_git::note_left(&ws.worktree_path, &ws.id).await {
            tracing::warn!("note branch of {}: {e}", ws.id);
        }
        self.forget_copy(ws).await?;
        self.fault("discard:rows").await;
        if !shared {
            self.remove_loop_worktree(ws).await;
        }
        Ok(())
    }

    /// The copy as a new workspace on a branch of its own, in the same worktree. Its rows get new
    /// ids: the workspace may come back here beside it.
    async fn keep_copy(&self, ws: &Workspace) -> Result<Workspace> {
        if let Some(kept) = self.shares_worktree(ws) {
            self.forget_copy(ws).await?;
            return Ok(kept);
        }
        let proj = self
            .store
            .project(&ws.project_id)
            .ok_or_else(|| EngineError(format!("project {:?} not found", ws.project_id)))?;
        let id = {
            let _g = self.id_mu.lock().await;
            let mgr = self.git_manager(&proj.repo_path);
            self.mint_workspace_id(&ws.project_id, Some(&mgr)).await
        };
        let have = SaveHave {
            parts: Vec::new(),
            commits: recur_git::known_tips(&proj.repo_path)
                .await
                .map_err(take::io_err)?,
        };
        let m = self.take(&ws.id, &have, take::Want::Parts).await?;
        let branch = if ws.branch.is_empty() {
            String::new()
        } else {
            let name = format!("{}-copy", ws.branch);
            recur_git::rename_branch_with_prefix(&ws.worktree_path, "", &name)
                .await
                .map_err(take::io_err)?
        };
        self.import_copy(ws, &id, &m).await?;
        self.store.update_workspace(&id, |w| {
            w.branch = branch;
            w.short = format!("{} (copy)", w.short);
        });
        self.forget_copy(ws).await?;
        let _ = std::fs::remove_dir_all(self.outgoing_dir(&ws.id));
        let kept = self.store.workspace(&id).ok_or("the copy is gone")?;
        self.publish_loop_updated(&id, kept.state.clone(), &kept.phase, kept.iteration);
        self.mark_save(&id, "change");
        Ok(kept)
    }

    /// Another workspace in the copy's worktree: the copy was kept already.
    fn shares_worktree(&self, ws: &Workspace) -> Option<Workspace> {
        self.store
            .workspaces()
            .into_iter()
            .find(|w| w.id != ws.id && w.worktree_path == ws.worktree_path)
    }

    /// Everything of a copy but its worktree.
    async fn forget_copy(&self, ws: &Workspace) -> Result<()> {
        self.store
            .drop_workspace_copy(&ws.id)
            .map_err(take::io_err)?;
        if let Some(p) = self.store.project(&ws.project_id) {
            self.prune_checkpoints(&p.repo_path, &ws.id).await;
        }
        let _ = std::fs::remove_dir_all(self.data_dir.join("workspaces").join(&ws.id));
        self.bus.publish(EngineEvent::WorkspaceDeleted(
            crate::bus::WorkspaceRef::new(&ws.id),
        ));
        Ok(())
    }

    /// Gives an idle workspace an id no other machine mints, as moving it needs. One that has
    /// such an id keeps it.
    pub async fn make_workspace_permanent(&self, id: &str) -> Result<Workspace> {
        let ws = self.movable_workspace(id)?;
        self.check_owner(id)?;
        if recur_domain::is_permanent(id) {
            return Ok(ws);
        }
        if self.workspace_busy(id) {
            return Err("the workspace is busy".into());
        }
        let named = recur_git::split_workspace_id(id)
            .and_then(|(project, slug)| recur_domain::new_workspace_id(&project, &slug).ok())
            .filter(|id| recur_domain::is_permanent(id));
        let to = match named {
            Some(to) => to,
            None => self.new_workspace_id(&ws.project_id, None).await,
        };
        self.rename_workspace_id(id, &to).await
    }

    /// Gives the workspace another id, announced as a hoist: views follow it.
    pub(crate) async fn rename_workspace_id(&self, from: &str, to: &str) -> Result<Workspace> {
        let Some(_hoist) = self.hold_pr_chat_hoist(&[from, to]).await else {
            return Err("this workspace is being removed".into());
        };
        let codes: Vec<String> = self
            .store
            .agents(from)
            .into_iter()
            .map(|a| a.code)
            .collect();
        let dirs = self.data_dir.join("workspaces");
        let (old, new) = (dirs.join(from), dirs.join(to));
        if old.is_dir() {
            std::fs::rename(&old, &new).map_err(|e| EngineError(e.to_string()))?;
        }
        let ws = match self.store.rename_workspace(from, to) {
            Ok(w) => w,
            Err(e) => {
                let _ = std::fs::rename(&new, &old);
                return Err(EngineError(e.to_string()));
            }
        };
        if let Some(p) = self.store.project(&ws.project_id) {
            self.rename_refs(&p.repo_path, from, to).await;
        }
        self.note_chat_hoist_aliases(from, to, &Default::default(), codes.clone());
        self.sync_chat_inbox();
        self.bus
            .publish(EngineEvent::WorkspaceHoisted(WorkspaceHoisted {
                chats_changed: true,
                from_workspace_id: from.to_owned(),
                moved_codes: Some(codes),
                workspace_id: to.to_owned(),
                ..WorkspaceHoisted::default()
            }));
        self.publish_loop_updated(to, ws.state.clone(), &ws.phase, ws.iteration);
        Ok(ws)
    }

    async fn rename_refs(&self, repo: &str, from: &str, to: &str) {
        for prefix in [recur_git::CHECKPOINT_REF_PREFIX, recur_git::SAVE_REF_PREFIX] {
            let old = format!("{prefix}{from}/");
            let moved: Vec<(String, String)> = recur_git::refs_below(repo, &old)
                .await
                .unwrap_or_default()
                .into_iter()
                .flat_map(|(r, oid)| {
                    let new = format!("{prefix}{to}/{}", &r[old.len()..]);
                    [(new, oid), (r, String::new())]
                })
                .collect();
            if let Err(e) = recur_git::update_refs(repo, &moved).await {
                tracing::warn!("rename refs of {from}: {e}");
            }
        }
    }

    /// Where tests stop the process.
    pub(crate) async fn fault(&self, point: &'static str) {
        let hook = self.hooks.lock().fault.clone();
        if hook.is_some_and(|f| f(point)) {
            std::future::pending::<()>().await;
        }
    }
}

/// Puts a release that did not happen back to a plain hold.
struct Releasing<'a> {
    eng: &'a Engine,
    id: &'a str,
}

impl Drop for Releasing<'_> {
    fn drop(&mut self) {
        if let Some(h) = self.eng.own.state.lock().holds.get_mut(self.id) {
            h.releasing = false;
        }
    }
}

/// A project's main copy, a pull request's chat and a removed workspace stay where they are.
fn movable(w: &Workspace) -> bool {
    !w.is_main && !w.is_pr_chat_host() && !w.archived
}

#[cfg(test)]
mod tests;
