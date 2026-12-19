//! Loop engage from a chat tab: one chat = one loop. The first Loop-mode
//! message starts this tab's walk with no conductor LLM turn (specialists do
//! the phase work; the planner carries the rename nudge); later messages talk
//! to the conductor.

use std::sync::Arc;

use recur_agent::UserImage;
use recur_agent::attach::strip_markers;
use recur_domain::{AgentRole, CHAT_MODE_LOOP, ChatAttachment, Workspace, WorkspaceState};
use tokio_util::sync::CancellationToken;

use crate::Engine;
use crate::codes::{MAESTRO_AGENT_CODE, is_pair_chat_code, loop_owner_code};
use crate::composer::ExpandOpts;
use crate::loop_registry::LOOP_MAP_SEP;
use crate::session_config::AgentConfig;
use crate::turn::finalize::CHAT_STOPPED_REPLY;
use crate::turn::mirror::SessionMirror;
use crate::view::composer::expand_quotes;
use crate::view::loops::{default_policy_id, workspace_loop_id, workspace_policy_id};
use crate::view::prompts::{parse_committed_prompt_line, prompt_takes_args};

impl Engine {
    /// Whether tab `code` already has its workflow, so a Loop-mode send goes
    /// to the conductor.
    pub(crate) fn loop_engaged(&self, ws: &Workspace, code: &str) -> bool {
        self.chat_loop_started(&ws.id, code) || (ws.has_run() && loop_owner_code(ws) == code)
    }

    /// One Loop-mode send on tab `code`: engages this tab's walk on the first
    /// message, else a conductor turn.
    pub async fn send_loop_chat_message(
        &self,
        ws: Workspace,
        code: &str,
        text: &str,
        attachments: &[ChatAttachment],
        display_text: &str,
    ) -> String {
        let (mut loop_id, mut policy_id) = self.chat_loop_policy(&ws.id, code);
        if loop_id.is_empty() {
            loop_id = ws.loop_id.trim().to_owned();
        }
        if policy_id.is_empty() {
            policy_id = ws.policy_id.trim().to_owned();
        }
        if self.loop_engaged(&ws, code) {
            return self
                .send_maestro_message_to(&ws.id, code, text, attachments, display_text)
                .await;
        }
        // A typed workflow action (the desktop sends it expanded) engages with its canned goal.
        let (mut text, mut display_text) = (text.to_owned(), display_text.to_owned());
        if let Some((slash, args)) = parse_committed_prompt_line(&text)
            && let Some(p) = self.lookup_prompt_action(&slash, false, None)
            && (args.is_empty() || prompt_takes_args(Some(&p)))
        {
            let opts = ExpandOpts {
                worktree: ws.worktree_path.clone(),
                workspace_id: ws.id.clone(),
                ..ExpandOpts::default()
            };
            let out = match self
                .run_prompt_action(&CancellationToken::new(), &p, &opts, &args)
                .await
            {
                Ok(out) if out.prompt.trim().is_empty() => return String::new(),
                Ok(out) => out,
                Err(e) => return format!("I couldn't run that prompt action: {e}"),
            };
            text = out.prompt;
            display_text = if out.display.trim().is_empty() {
                p.name.clone()
            } else {
                out.display
            };
            if !p.loop_id.trim().is_empty() {
                loop_id = p.loop_id.trim().to_owned();
                policy_id = self.action_policy(&ws, code, &loop_id);
            }
        }
        let (text, display_text) = (text.as_str(), display_text.as_str());
        let (mut life, held) = self.lock_chat_life(&ws.id, code).await;
        if !held {
            return "I can't find that workspace anymore: it may have been removed.".into();
        }
        let (text, imgs) = match crate::attachments::prepare_chat_attachments(
            &self.data_dir,
            &ws.id,
            text,
            attachments,
        ) {
            Ok(v) => v,
            Err(_) => {
                return "I couldn't save that image attachment. Try a smaller PNG/JPEG/GIF/WebP."
                    .into();
            }
        };
        if text.is_empty() && imgs.is_empty() {
            return String::new();
        }
        // No conductor turn on engage: the provisional label is a
        // placeholder and the planner turn carries the rename nudge.
        let mut name_from = display_text.trim().to_owned();
        let mut goal = strip_markers(&text);
        if goal.is_empty() && !imgs.is_empty() {
            goal = "image attachment".into();
        }
        if name_from.is_empty() {
            name_from = goal.clone();
        }
        if goal.is_empty() {
            goal = name_from.clone();
        }
        if name_from.is_empty() {
            return String::new();
        }
        let ws = self.drop_early_titles(ws, code, &name_from);
        // The working copy outlives its chats: a new goal must not inherit
        // another chat's todos or an earlier workflow's plan.
        let ws = if ws.is_main && ws.plan.as_ref().is_some_and(|p| p.chat_code != code) {
            self.store
                .update_workspace(&ws.id, |w| {
                    w.plan = None;
                    w.definition_of_done.clear();
                })
                .unwrap_or(ws)
        } else {
            ws
        };
        let nudge = self.rename_nudge_prompt(&ws.id, code, CHAT_MODE_LOOP, &name_from);
        if !nudge.is_empty() {
            self.loop_rename_nudge
                .lock()
                .insert(format!("{}{LOOP_MAP_SEP}{code}", ws.id), nudge);
        }
        if !ws.has_run() {
            let on = self.effective_chat_simplify(&ws.id, code);
            self.remember_chat_simplify(&ws.id, code, on);
            self.remember_chat_simplify(&ws.id, MAESTRO_AGENT_CODE, on);
            self.ensure_pair_agent(&ws.id, code, "");
            self.maybe_apply_provisional_workspace_title(&ws, &name_from);
        }
        self.stamp_chat_loop(
            &ws.id,
            code,
            &loop_id,
            &policy_id,
            &goal,
            display_text,
            false,
        );
        self.stamp_loop_goal_images(&ws.id, code, &imgs);
        self.maybe_apply_provisional_chat_title(&ws.id, code, &name_from);
        self.record_loop_engage_user(&ws.id, code, &text, display_text, &imgs);
        // The start locks this tab itself.
        life.unlock();
        let slot = self.chat_tab_slot(&ws.id, code);
        let stop_gen = slot.stop_gen();
        let halted = || {
            if slot.stop_gen() != stop_gen {
                return Some(CHAT_STOPPED_REPLY.to_owned());
            }
            self.store.agent(&ws.id, code).is_none().then(String::new)
        };
        let engage = Arc::clone(self.engage_locks.lock().entry(ws.id.clone()).or_default());
        let _engaging = engage.lock().await;
        if let Some(reply) = halted() {
            return reply;
        }
        let ready = self
            .catch_up_before_review(&ws.id, code, &loop_id, &policy_id)
            .await;
        if let Some(reply) = halted() {
            return reply;
        }
        if !ready {
            return String::new();
        }
        // Read again: a sibling tab may have engaged while this one waited.
        if !self.store.workspace(&ws.id).is_some_and(|w| w.has_run()) {
            self.store
                .update_workspace(&ws.id, |w| w.loop_chat_code = code.to_owned());
            if let Err(e) = self
                .start_run_on_workspace_with(&ws.id, &goal, &loop_id, &policy_id)
                .await
            {
                return format!("I couldn't engage the workflow: {e}");
            }
            let (_life2, held) = self.lock_chat_life(&ws.id, code).await;
            if !held || self.store.agent(&ws.id, code).is_none() {
                return String::new();
            }
            self.stamp_loop_owner(&ws.id, code, &loop_id, &policy_id, &goal, display_text);
            return String::new();
        }
        // Another chat already engaged this worktree: this tab still gets its
        // own walk from its [[loop]] entry, never a sibling's checkpoint.
        let (mut life, held) = self.lock_chat_life(&ws.id, code).await;
        if !held || self.store.agent(&ws.id, code).is_none() {
            return String::new();
        }
        self.stamp_chat_loop(&ws.id, code, "", "", "", "", true);
        life.unlock();
        self.start_chat_loop_walk(&ws.id, code, &loop_id, &policy_id, &goal)
            .await;
        String::new()
    }

    /// The policy a workflow action starts `loop_id` with on tab `code`: the one picked with
    /// that workflow on the tab or workspace, else the workflow's own.
    pub(crate) fn action_policy(&self, ws: &Workspace, code: &str, loop_id: &str) -> String {
        let set = self.store.settings();
        let (tab_loop, policy) = self.chat_loop_policy(&ws.id, code);
        let ws_loop = workspace_loop_id(Some(ws), Some(&set));
        let picked = tab_loop == loop_id || (tab_loop.is_empty() && ws_loop == loop_id);
        if picked && !policy.is_empty() {
            policy
        } else if picked && ws_loop == loop_id {
            workspace_policy_id(Some(ws), Some(&set))
        } else {
            default_policy_id(Some(&set), loop_id)
        }
    }

    /// The project's Update with base before review, when this engage's
    /// workflow opens on a review (`start = "review"` on its entry phase).
    /// False when a failed update is still in the worktree.
    async fn catch_up_before_review(
        &self,
        workspace_id: &str,
        code: &str,
        loop_id: &str,
        policy_id: &str,
    ) -> bool {
        let on = self
            .store
            .workspace(workspace_id)
            .and_then(|w| self.store.project(&w.project_id))
            .is_some_and(|p| p.update_base_before_review);
        let review_first = on
            && self
                .resolve_guard(loop_id, policy_id, &self.store.policy().autonomy)
                .is_ok_and(|g| {
                    let lp = g.loop_def;
                    lp.phases
                        .iter()
                        .any(|ph| ph.id == lp.entry && ph.start == "review")
                });
        !review_first || self.update_base_before_review(workspace_id, code).await
    }

    /// Stores this tab's `[[loop]]` + `[[policy]]` before engage.
    pub async fn remember_chat_loop_policy(
        &self,
        workspace_id: &str,
        code: &str,
        loop_id: &str,
        policy_id: &str,
    ) {
        if self.store.workspace(workspace_id).is_none() {
            return;
        }
        let mut code = crate::codes::normalize_pair_chat_code(code);
        if code != MAESTRO_AGENT_CODE && !is_pair_chat_code(&code) {
            code = crate::codes::PAIR_AGENT_CODE.to_owned();
        }
        let (_life, held) = self.lock_chat_life(workspace_id, &code).await;
        if !held {
            return;
        }
        if self.store.agent(workspace_id, &code).is_none() {
            if code == MAESTRO_AGENT_CODE {
                self.ensure_maestro_agent(workspace_id, "");
            } else {
                self.ensure_pair_agent(workspace_id, &code, "");
            }
        }
        self.stamp_chat_loop(workspace_id, &code, loop_id, policy_id, "", "", false);
    }

    /// Persists the engage message's user bubble without a conductor turn.
    pub fn record_loop_engage_user(
        &self,
        workspace_id: &str,
        code: &str,
        text: &str,
        display_text: &str,
        imgs: &[UserImage],
    ) {
        self.ensure_pair_agent(workspace_id, code, "");
        let sess = match self.store.session_for_loop_agent(workspace_id, code) {
            Some(s) => s,
            None => {
                let provider = self.settings().coder_model().provider;
                let Some(s) = self.ensure_agent_session(
                    workspace_id,
                    AgentRole::Coder.as_str(),
                    code,
                    "Agent",
                    &provider,
                ) else {
                    return;
                };
                s
            }
        };
        let expanded = expand_quotes(text);
        let display = if display_text.is_empty() && expanded != text {
            text
        } else {
            display_text
        };
        SessionMirror::new(
            std::sync::Arc::clone(&self.store),
            &sess.id,
            "",
            &sess.provider,
        )
        .record_user("", &expanded, display, imgs);
    }

    /// Begins this chat's graph walk: beside a live sibling as a second
    /// walk keyed by chat, or (idle workspace) re-dispatched from the new
    /// `[[loop]]` entry.
    pub(crate) async fn start_chat_loop_walk(
        &self,
        workspace_id: &str,
        code: &str,
        loop_id: &str,
        policy_id: &str,
        goal: &str,
    ) {
        if self.running_loop_by_chat(workspace_id, code).is_some() {
            return;
        }
        let (mut life, held) = self.lock_chat_life(workspace_id, code).await;
        if !held || self.store.agent(workspace_id, code).is_none() {
            return;
        }
        let Some(mut rec) = self.store.workspace(workspace_id) else {
            return;
        };
        if rec.worktree_path.is_empty() || self.creating_in_flight(workspace_id) {
            return;
        }
        if !loop_id.trim().is_empty() {
            rec.loop_id = loop_id.to_owned();
        }
        if !policy_id.trim().is_empty() {
            rec.policy_id = policy_id.to_owned();
        }
        rec.loop_chat_code = code.to_owned();
        let (g, d) = self.chat_loop_goal(workspace_id, code);
        let display = if g == goal.trim() { d } else { String::new() };
        let goal = match display.as_str() {
            "" => expand_quotes(goal),
            _ => goal.into(),
        };
        rec.replace_goal(&goal, &display);
        if self.has_open_sibling_walk(workspace_id, code) {
            life.unlock();
            self.dispatch_fresh_chat_walk(rec).await;
            return;
        }
        let (lid, pid, g, d) = (
            loop_id.to_owned(),
            policy_id.to_owned(),
            goal.into_owned(),
            display.clone(),
        );
        self.store.update_workspace(workspace_id, |w| {
            if !lid.trim().is_empty() {
                w.loop_id = lid;
            }
            if !pid.trim().is_empty() {
                w.policy_id = pid;
            }
            w.loop_chat_code = code.to_owned();
            w.replace_goal(&g, &d);
            w.checkpoint = None;
            w.iteration = 0;
        });
        if rec.state == WorkspaceState::Merged {
            return;
        }
        life.unlock();
        self.run_start_walk_hook();
        if self.running_loop_by_id(workspace_id).is_some() {
            self.dispatch_fresh_chat_walk(rec).await;
            return;
        }
        self.set_workspace_state(workspace_id, WorkspaceState::Paused, "starting");
        self.resume_with_owner(workspace_id, code).await;
    }

    async fn dispatch_fresh_chat_walk(&self, mut rec: Workspace) {
        if !self.gov.try_acquire_loop() {
            return;
        }
        rec.checkpoint = None;
        rec.iteration = 0;
        if self.dispatch_additional_chat_run(rec).await.is_err() {
            self.gov.release_loop();
            return;
        }
        self.publish_resource();
    }

    /// Another chat's walk still runs on this worktree (not one just
    /// stopped whose agent row is gone).
    pub fn has_open_sibling_walk(&self, workspace_id: &str, code: &str) -> bool {
        let code = code.trim();
        self.running_loops_on(workspace_id).iter().any(|rl| {
            let c = rl.handle.chat_code();
            let c = c.trim();
            !c.is_empty() && c != code && self.store.agent(workspace_id, c).is_some()
        })
    }

    /// Records this tab as the workspace's conductor and stamps its loop.
    pub fn stamp_loop_owner(
        &self,
        workspace_id: &str,
        code: &str,
        loop_id: &str,
        policy_id: &str,
        goal: &str,
        display: &str,
    ) {
        self.store.update_workspace(workspace_id, |w| {
            w.loop_chat_code = code.to_owned();
            if !loop_id.trim().is_empty() {
                w.loop_id = loop_id.to_owned();
            }
            if !policy_id.trim().is_empty() {
                w.policy_id = policy_id.to_owned();
            }
        });
        let (mut goal, mut display) = (goal.to_owned(), display.to_owned());
        if goal.trim().is_empty()
            && let Some(rec) = self.store.workspace(workspace_id)
        {
            goal = rec.goal;
            display = rec.goal_display;
        }
        self.stamp_chat_loop(
            workspace_id,
            code,
            loop_id,
            policy_id,
            &goal,
            &display,
            true,
        );
    }

    /// Records the opening paste set on this tab's loop session.
    pub fn stamp_loop_goal_images(&self, workspace_id: &str, code: &str, imgs: &[UserImage]) {
        if code != MAESTRO_AGENT_CODE && !is_pair_chat_code(code) {
            return;
        }
        let ids: Vec<String> = imgs
            .iter()
            .map(|i| i.id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        if code == MAESTRO_AGENT_CODE {
            self.ensure_maestro_agent_with_status(workspace_id, "", "idle");
        } else {
            self.ensure_pair_agent(workspace_id, code, "");
        }
        let (kind, name, provider) = self.chat_session_meta(workspace_id, code);
        let Some(sess) = self.ensure_agent_session(workspace_id, &kind, code, &name, &provider)
        else {
            return;
        };
        let mut cfg = AgentConfig::parse(&sess.config_json);
        cfg.goal_images = Some(ids);
        if let Ok(raw) = serde_json::to_string(&cfg) {
            let _ = self.store.update_session_config_json(&sess.id, &raw);
        }
    }
}
