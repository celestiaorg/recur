//! Starting a workspace with its first message, which is kept before anything is made, so that
//! whoever asked may go away, and which is sent once.

use recur_domain::{
    Activity, CHAT_MODE_LOOP, WorkspaceStart, WorkspaceState, is_permanent, normalize_chat_mode,
};

use super::create::PHASE_CREATING;
use crate::Engine;
use crate::codes::PAIR_AGENT_CODE;
use crate::core::{EngineError, Result};

/// A wakeup due this soon is waited for awake.
const SOON_MS: i64 = 10 * 60_000;

impl Engine {
    /// Makes the workspace `s` describes and returns its row once the first message is on disk.
    /// Called again with the same id it makes and sends nothing more.
    pub async fn begin_with_opening(&self, s: &WorkspaceStart) -> Result<recur_domain::Workspace> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if !is_permanent(&s.id) || s.id.starts_with('.') || !s.id.chars().all(plain) {
            return Err("that is no id for a new workspace".into());
        }
        self.check_owner(&s.id)?;
        let here = self.store.workspace(&s.id);
        let ws = match here {
            Some(ws) => ws,
            None => {
                let mut ws = self
                    .creating_row(&s.project_id, &s.name, &s.base_branch)
                    .await?;
                ws.branch = self.workspace_branch(&recur_git::workspace_slug(&s.id));
                ws.id.clone_from(&s.id);
                ws.loop_id.clone_from(&s.loop_id);
                ws.policy_id.clone_from(&s.policy_id);
                let _one = self.id_mu.lock().await;
                match self.store.workspace(&s.id) {
                    Some(ws) => ws,
                    None => self
                        .store
                        .add_workspace(ws)
                        .map_err(|e| EngineError(e.to_string()))?,
                }
            }
        };
        let kept = self.store.keep_opening(s);
        kept.map_err(|e| EngineError(e.to_string()))?;
        // The dock reads it while the worktree is still being made.
        self.ensure_pair_agent(&ws.id, PAIR_AGENT_CODE, &s.model);
        self.remember_workspace_chat_selection(
            &ws.id,
            PAIR_AGENT_CODE,
            &s.model,
            Some(&s.flags),
            &s.mode,
            s.simplify,
        )
        .await;
        self.fault("start:kept").await;
        self.publish_loop_updated(&ws.id, ws.state.clone(), &ws.phase, ws.iteration);
        self.go_on_creating(&ws.id);
        self.mark_save(&ws.id, "change");
        Ok(ws)
    }

    /// Goes on with a workspace whose first message was not sent.
    fn go_on_creating(&self, id: &str) {
        if self.creating_in_flight(id) {
            return;
        }
        let Some(ws) = self.store.workspace(id) else {
            return;
        };
        if ws.archived || ws.released.is_some() {
            return;
        }
        if ws.phase != PHASE_CREATING {
            let (e, id) = (self.arc(), id.to_owned());
            tokio::spawn(async move { e.send_opening(&id).await });
            return;
        }
        let there = std::path::Path::new(&ws.worktree_path).is_dir();
        if ws.worktree_path.is_empty() || !there {
            return self.start_allocate(ws);
        }
        // It was cut short in its setup, which runs again.
        self.store.update_workspace(id, |w| {
            w.phase = "failed".into();
            w.last_error = "setup command failed: it was cut short".into();
        });
        let (e, id) = (self.arc(), id.to_owned());
        tokio::spawn(async move {
            if let Err(err) = e.retry_workspace_setup(&id).await {
                e.fail_creating(&id, &err.0);
            }
        });
    }

    /// What was asked for and not sent when this process ended. Call at startup.
    pub(crate) fn recover_openings(&self) {
        for id in self.store.unsent_openings().unwrap_or_default() {
            self.go_on_creating(&id);
        }
    }

    /// Sends what a workspace starts with, whose worktree is there now.
    pub(crate) async fn send_opening(&self, id: &str) {
        {
            let mut sending = self.openings.lock();
            if !sending.insert(id.to_owned()) {
                return;
            }
        }
        self.send_opening_once(id).await;
        self.openings.lock().remove(id);
    }

    async fn send_opening_once(&self, id: &str) {
        let s = match self.store.opening(id) {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => return tracing::error!("opening of {id}: {e}"),
        };
        if s.text.trim().is_empty() && s.attachments.is_empty() {
            return self.opening_over(id);
        }
        if self.said_something(id) {
            // Sent by a process that ended before it could say so.
            return self.opening_over(id);
        }
        self.ensure_pair_agent(id, PAIR_AGENT_CODE, &s.model);
        if normalize_chat_mode(&s.mode) == CHAT_MODE_LOOP {
            self.remember_chat_loop_policy(id, PAIR_AGENT_CODE, &s.loop_id, &s.policy_id)
                .await;
        }
        let label = match s.display.trim() {
            "" => s.text.as_str(),
            d => d,
        };
        self.apply_provisional_titles(id, PAIR_AGENT_CODE, label);
        self.fault("start:send").await;
        let reply = self
            .send_workspace_message(
                id,
                PAIR_AGENT_CODE,
                &s.text,
                &s.model,
                Some(&s.flags),
                &s.attachments,
                &s.mode,
                s.display.trim(),
            )
            .await;
        if self.is_shutting_down() {
            return;
        }
        if !self.said_something(id) && !self.store.workspace(id).is_some_and(|w| w.has_run()) {
            // It was refused before there was a turn: a person sees why, and it is not lost.
            tracing::warn!("opening of {id}: {reply}");
            self.persist_chat_failure(
                id,
                PAIR_AGENT_CODE,
                &s.text,
                s.display.trim(),
                &reply,
                0,
                &recur_agent::TurnResult::default(),
                false,
                "",
            );
        }
        self.opening_over(id);
    }

    fn opening_over(&self, id: &str) {
        if let Err(e) = self.store.opening_sent(id) {
            tracing::error!("opening of {id}: {e}");
        }
    }

    /// The first chat has a message of a person, or a workflow began.
    fn said_something(&self, id: &str) -> bool {
        if self.store.workspace(id).is_some_and(|w| w.has_run()) {
            return true;
        }
        let session = self.store.session_for_loop_agent(id, PAIR_AGENT_CODE);
        let said = session.and_then(|s| self.store.session_transcript(&s.id).ok().flatten());
        said.is_some_and(|m| m.iter().any(|m| m.role == "user"))
    }

    /// What this host does, for whoever decides when it may stop.
    pub fn activity(&self) -> Activity {
        let now = self.now().timestamp_millis();
        let next_due = self.store.next_due().ok().flatten().unwrap_or(0);
        let unsent = self.store.unsent_openings().unwrap_or_default();
        let wants = |id: &String| {
            let ws = self.store.workspace(id);
            ws.is_some_and(|w| !w.archived && w.released.is_none() && w.phase != "failed")
        };
        let holding = !self.pending_permissions().is_empty();
        let loops = self.all_running_loops();
        let busy = self.governor().agents_running() > 0
            || !self.live_chat_turns().is_empty()
            || loops.iter().any(|l| !l.handle.is_parked())
            || !self.creating.lock().is_empty()
            || !self.resuming_chats.lock().is_empty()
            || unsent.iter().any(wants)
            || self.store.workspaces().iter().any(|w| {
                w.state == WorkspaceState::Queued && w.has_run() && !w.archived
                    || self.procs_run(&w.id)
            });
        Activity {
            working: (busy && !holding) || (next_due != 0 && next_due < now + SOON_MS),
            needs_you: holding
                || !self.pending_ask_users().is_empty()
                || self
                    .store
                    .workspaces()
                    .iter()
                    .any(|w| w.state == WorkspaceState::Escalated && !w.archived),
            holding,
            next_due,
        }
    }

    /// Whether a process an agent started in the background runs, which it is told the end of.
    fn procs_run(&self, workspace_id: &str) -> bool {
        self.terminals.as_ref().is_some_and(|t| {
            let all = t.list(workspace_id);
            let quiet = &self.procs.lock().quiet;
            all.iter()
                .any(|s| !s.started_by.is_empty() && !s.exited && !quiet.contains(&s.id))
        })
    }
}
