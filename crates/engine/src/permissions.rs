//! The human permission broker: agent permission prompts reach a human and
//! block the asking MCP handler (or Codex approval) until an answer or the
//! turn's end, and only until Settings' permission timeout when one is set.
//! The turn's own deadlines stand still meanwhile. A Recur tool called by a
//! CLI that cannot hold a tool call that long is parked as a question instead
//! ([`Engine::request_permission`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use recur_agent::PermissionAbandoned;
use recur_agent_tools::{HostError, PermissionAsk, PermissionVerdict};
use recur_domain::{
    Group, InboxItem, PERMISSION_MODE_BYPASS, PERMISSION_MODE_DENY, PermissionDecision,
    PermissionRequest,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::Engine;
use crate::bus::{EngineEvent, PermissionResolved};
use crate::codes::chat_turn_key;
use crate::text::unix_nanos;

/// The tool result of a call whose approval was parked as a question.
pub const PERMISSION_PARK_RESULT: &str = "This call was not run: it needs the user's approval, which was delivered to them as a question. Stop now and wait: their answer will arrive as a later message naming this call. Do not retry it or continue working.";

/// The UI asks inline in the chat thread.
pub const PERMISSION_SURFACE_CHAT: &str = "chat";
/// An unattended loop agent: floating prompt plus an inbox row.
pub const PERMISSION_SURFACE_LOOP: &str = "loop";

type Notify = Arc<dyn Fn(&PermissionRequest) + Send + Sync>;
type Resolved = Arc<dyn Fn(&str, &PermissionDecision) + Send + Sync>;

struct Pending {
    req: PermissionRequest,
    done: oneshot::Sender<PermissionDecision>,
}

#[derive(Default)]
struct BrokerState {
    pending: HashMap<String, Pending>,
    /// Tools the human allowed with "remember", per turn (workspace/agent).
    approved: HashMap<String, HashSet<String>>,
    seq: u64,
}

/// Routes permission requests to a human. Every method is safe for
/// concurrent use: requests arrive on MCP tasks, answers on the UI's.
#[derive(Default)]
pub struct PermissionBroker {
    state: Mutex<BrokerState>,
    /// Woken whenever the pending set changes.
    changed: tokio::sync::Notify,
    notify: Mutex<Option<Notify>>,
    resolved: Mutex<Option<Resolved>>,
}

/// A request's place in the queue: it leaves when the asker stops waiting,
/// also when the asking call itself is dropped (its CLI gave up).
struct Queued<'a> {
    broker: &'a PermissionBroker,
    id: &'a str,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.broker
            .withdraw(self.id, "the agent stopped before this was answered");
    }
}

fn turn_key(workspace_id: &str, agent_code: &str) -> String {
    format!("{workspace_id}/{agent_code}")
}

impl PermissionBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Announces each new request.
    pub fn set_notify(&self, f: impl Fn(&PermissionRequest) + Send + Sync + 'static) {
        *self.notify.lock() = Some(Arc::new(f));
    }

    /// Announces that a request left the queue (answered, expired, abandoned).
    pub fn set_resolved(&self, f: impl Fn(&str, &PermissionDecision) + Send + Sync + 'static) {
        *self.resolved.lock() = Some(Arc::new(f));
    }

    /// Blocks until the human answers, `cancel` fires (abandoned), or
    /// `timeout`, when there is one, denies. An expiry is a verdict, not an
    /// error.
    pub async fn request(
        &self,
        cancel: &CancellationToken,
        mut req: PermissionRequest,
        timeout: Option<Duration>,
    ) -> Result<PermissionDecision, PermissionAbandoned> {
        let key = turn_key(&req.workspace_id, &req.agent_code);
        let rx = {
            let mut st = self.state.lock();
            if st.approved.get(&key).is_some_and(|s| s.contains(&req.tool)) {
                return Ok(PermissionDecision {
                    allow: true,
                    reason: "already approved for this turn".into(),
                    remember: false,
                });
            }
            st.seq += 1;
            req.id = format!("perm-{}-{}", unix_nanos(), st.seq);
            let (tx, rx) = oneshot::channel();
            st.pending.insert(
                req.id.clone(),
                Pending {
                    req: req.clone(),
                    done: tx,
                },
            );
            rx
        };
        let _queued = Queued {
            broker: self,
            id: &req.id,
        };
        self.changed.notify_waiters();
        let notify = self.notify.lock().clone();
        if let Some(f) = notify {
            f(&req);
        }
        let expiry = async {
            match timeout {
                Some(d) => {
                    tokio::time::sleep(d).await;
                    timeout_reason(d)
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            d = rx => Ok(d.unwrap_or_default()),
            _ = cancel.cancelled() => Err(PermissionAbandoned),
            reason = expiry => {
                self.withdraw(&req.id, &reason);
                Ok(PermissionDecision {
                    reason,
                    ..PermissionDecision::default()
                })
            }
        }
    }

    /// Sleeps for `d`, not counting the time a request of `workspace_id`
    /// waits on the human.
    pub(crate) async fn sleep_unless_waiting(&self, workspace_id: &str, d: Duration) {
        let mut left = d;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let waiting = self
                .state
                .lock()
                .pending
                .values()
                .any(|p| p.req.workspace_id == workspace_id);
            if waiting {
                changed.await;
                continue;
            }
            let start = tokio::time::Instant::now();
            tokio::select! {
                () = tokio::time::sleep(left) => return,
                () = changed => left = left.saturating_sub(start.elapsed()),
            }
        }
    }

    /// Resolves a pending request. False when it is unknown or already
    /// answered, so a double click is harmless.
    pub fn answer(&self, id: &str, d: PermissionDecision) -> bool {
        let p = {
            let mut st = self.state.lock();
            let Some(p) = st.pending.remove(id) else {
                return false;
            };
            // Each bundle install is approved on its own: it can add code
            // that runs as the user.
            if d.allow && d.remember && p.req.tool != recur_agent_tools::names::mcp::INSTALL_BUNDLE
            {
                st.approved
                    .entry(turn_key(&p.req.workspace_id, &p.req.agent_code))
                    .or_default()
                    .insert(p.req.tool.clone());
            }
            p
        };
        self.changed.notify_waiters();
        let _ = p.done.send(d.clone());
        self.publish_resolved(id, &d);
        true
    }

    /// Unanswered requests ordered by id, so a reloading UI rebuilds its
    /// queue.
    pub fn pending(&self) -> Vec<PermissionRequest> {
        let mut out: Vec<PermissionRequest> = self
            .state
            .lock()
            .pending
            .values()
            .map(|p| p.req.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Denies everything still pending for a finished turn and drops its
    /// remembered approvals.
    pub fn end_turn(&self, workspace_id: &str, agent_code: &str) {
        let stale: Vec<Pending> = {
            let mut st = self.state.lock();
            st.approved.remove(&turn_key(workspace_id, agent_code));
            let ids: Vec<String> = st
                .pending
                .iter()
                .filter(|(_, p)| {
                    p.req.workspace_id == workspace_id && p.req.agent_code == agent_code
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| st.pending.remove(id)).collect()
        };
        self.changed.notify_waiters();
        for p in stale {
            let d = PermissionDecision {
                reason: "the turn ended before this was answered".into(),
                ..PermissionDecision::default()
            };
            let _ = p.done.send(d.clone());
            self.publish_resolved(&p.req.id, &d);
        }
    }

    /// Takes an unanswered request off the queue; nothing when it left.
    fn withdraw(&self, id: &str, reason: &str) {
        if self.state.lock().pending.remove(id).is_none() {
            return;
        }
        self.changed.notify_waiters();
        self.publish_resolved(
            id,
            &PermissionDecision {
                reason: reason.to_owned(),
                ..PermissionDecision::default()
            },
        );
    }

    fn publish_resolved(&self, id: &str, d: &PermissionDecision) {
        let f = self.resolved.lock().clone();
        if let Some(f) = f {
            f(id, d);
        }
    }
}

/// Why an unanswered request was denied.
fn timeout_reason(d: Duration) -> String {
    format!(
        "no answer within {}: denied automatically",
        recur_project::runconfig::go_duration(d)
    )
}

impl Engine {
    /// Asks the human and waits, with the asking chat turn's deadline held.
    pub(crate) async fn ask_permission(
        &self,
        cancel: &CancellationToken,
        mut req: PermissionRequest,
    ) -> Result<PermissionDecision, PermissionAbandoned> {
        if req.surface.is_empty() {
            req.surface = self
                .permission_surface_for(&req.workspace_id, &req.agent_code)
                .to_owned();
        }
        let _held = self
            .live_chat_turn(&req.workspace_id, &req.agent_code)
            .map(|t| t.hold_deadline());
        self.perms
            .request(cancel, req, self.settings().permission_timeout())
            .await
    }

    /// How the UI should ask: an in-flight chat turn on this tab is watched
    /// by a human (even with a loop running); an unattended loop agent gets
    /// the floating/inbox surface.
    pub fn permission_surface_for(&self, workspace_id: &str, agent_code: &str) -> &'static str {
        if self
            .chats
            .lock()
            .contains_key(&chat_turn_key(workspace_id, agent_code))
        {
            return PERMISSION_SURFACE_CHAT;
        }
        if self.running_loop_by_id(workspace_id).is_some() {
            return PERMISSION_SURFACE_LOOP;
        }
        PERMISSION_SURFACE_CHAT
    }

    /// Gates a Recur tool by the machine permission mode: bypass runs, ask
    /// goes through the approval prompt, deny refuses `what`.
    pub(crate) async fn machine_permission(
        &self,
        cancel: &CancellationToken,
        workspace_id: &str,
        chat: &str,
        tool: &str,
        input: serde_json::Value,
        what: &str,
    ) -> Result<(), HostError> {
        match self.settings().permission_mode() {
            PERMISSION_MODE_BYPASS => return Ok(()),
            PERMISSION_MODE_DENY => {
                return Err(HostError(format!(
                    "permission denied: {what} need approval"
                )));
            }
            _ => {}
        }
        let v = self
            .request_permission(
                cancel,
                workspace_id,
                chat,
                PermissionAsk {
                    tool: tool.into(),
                    input: input.to_string(),
                    tool_use_id: String::new(),
                },
            )
            .await?;
        if v.allow {
            return Ok(());
        }
        let reason = if v.reason.is_empty() {
            "denied"
        } else {
            &v.reason
        };
        Err(HostError(format!("permission denied: {reason}")))
    }

    /// Host `request_permission`: the engine half of the Claude permission
    /// prompt tool, Recur's own gated tools and the compatible harness's Bash
    /// gate. When the CLI cannot hold a tool call for long, an unanswered
    /// request is parked: the asking chat turn ends and the answer starts the
    /// next one.
    pub async fn request_permission(
        &self,
        cancel: &CancellationToken,
        workspace_id: &str,
        agent_code: &str,
        ask: PermissionAsk,
    ) -> Result<PermissionVerdict, HostError> {
        if self
            .ask_users
            .take_grant(workspace_id, agent_code, &ask.tool, &ask.input)
        {
            return Ok(PermissionVerdict {
                allow: true,
                reason: String::new(),
            });
        }
        let request = self.ask_permission(
            cancel,
            PermissionRequest {
                workspace_id: workspace_id.to_owned(),
                agent_code: agent_code.to_owned(),
                summary: recur_agent::permission::summary(&ask.tool, &ask.input),
                tool: ask.tool.clone(),
                input: ask.input.clone(),
                ..PermissionRequest::default()
            },
        );
        let turn = self.live_chat_turn(workspace_id, agent_code);
        let hold = self
            .mcp_call_holds
            .lock()
            .get(&chat_turn_key(workspace_id, agent_code))
            .copied();
        let d = match hold.filter(|_| turn.is_some() && !workspace_id.is_empty()) {
            None => request.await,
            Some(hold) => match tokio::time::timeout(hold, request).await {
                Ok(d) => d,
                Err(_) => {
                    self.park_permission(workspace_id, agent_code, ask, hold);
                    return Err(HostError::new(PERMISSION_PARK_RESULT));
                }
            },
        }
        .map_err(|e| HostError(e.to_string()))?;
        Ok(PermissionVerdict {
            allow: d.allow,
            reason: d.reason,
        })
    }

    /// Re-asks an unanswered request as a parked question.
    fn park_permission(
        &self,
        workspace_id: &str,
        agent_code: &str,
        ask: PermissionAsk,
        waited: Duration,
    ) {
        let id = self.ask_user_approval(workspace_id, agent_code, ask);
        let Some(timeout) = self.settings().permission_timeout() else {
            return;
        };
        let eng = self.arc();
        tokio::spawn(async move {
            tokio::time::sleep(timeout.saturating_sub(waited)).await;
            eng.answer_ask_user(&id, "", &timeout_reason(timeout), Vec::new());
        });
    }

    /// Resolves a pending permission request from the UI. False when it is
    /// already gone (another window, timeout, turn ended).
    pub fn answer_permission(&self, id: &str, d: PermissionDecision) -> bool {
        self.perms.answer(id, d)
    }

    /// Unanswered permission requests (UI reload).
    pub fn pending_permissions(&self) -> Vec<PermissionRequest> {
        self.perms.pending()
    }

    /// The broker (tests ask through it directly).
    pub fn permission_broker(&self) -> &PermissionBroker {
        &self.perms
    }

    /// `permission.requested`; a loop turn also raises an inbox row and an
    /// OS notification, since nobody may be watching the autopilot.
    pub(crate) fn publish_permission_requested(&self, req: &PermissionRequest) {
        self.mark_save(&req.workspace_id, "waiting");
        self.bus
            .publish(EngineEvent::PermissionRequested(req.clone()));
        if req.surface != PERMISSION_SURFACE_LOOP {
            return;
        }
        self.store.add_inbox_item(InboxItem {
            id: req.id.clone(),
            group: Group::Needs.as_str().to_owned(),
            kind: "pause".into(),
            title: format!(
                "Permission needed: <b>{}</b>",
                recur_agent::permission::tool_label(&req.tool)
            ),
            sub: req.summary.clone(),
            action: "Answer".into(),
            action_class: "urgent".into(),
            unread: true,
            target: format!("workspace:{}", req.workspace_id),
            workspace_id: req.workspace_id.clone(),
            ..InboxItem::default()
        });
        self.publish_inbox_updated();
        self.publish_notify(
            "Permission needed",
            &req.summary,
            &format!("workspace:{}", req.workspace_id),
        );
        self.publish_resource();
    }

    /// `permission.resolved`: the request left the queue.
    pub(crate) fn publish_permission_resolved(&self, id: &str, d: &PermissionDecision) {
        self.store.remove_inbox_item(id);
        self.bus
            .publish(EngineEvent::PermissionResolved(PermissionResolved {
                allow: d.allow,
                id: id.to_owned(),
                reason: d.reason.clone(),
            }));
        self.publish_inbox_updated();
        self.publish_resource();
    }
}

#[cfg(test)]
mod tests;
