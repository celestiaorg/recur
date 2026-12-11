//! The generated method table and dispatch, and which events each device sees.

use futures::future::BoxFuture;
use recur_services::Services;
use serde::Serialize;

use crate::protocol::{Args, CallError, ErrorCode};

/// One service method.
#[derive(Debug)]
pub struct Method {
    /// `workspaces.create_workspace`.
    pub name: &'static str,
    /// Argument names and their owned types, in order.
    pub args: &'static [(&'static str, &'static str)],
    pub ret: &'static str,
    pub scope: Scope,
}

/// Which devices may make a call or see an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    None,
    Desktop,
    Phone,
}

/// A dispatched call: the result as JSON text.
pub type Call = BoxFuture<'static, Result<String, CallError>>;

fn encode<T: Serialize, E: Into<CallError>>(r: Result<T, E>) -> Result<String, CallError> {
    serde_json::to_string(&r.map_err(Into::into)?)
        .map_err(|e| CallError::new(ErrorCode::Internal, e.to_string()))
}

include!(concat!(env!("OUT_DIR"), "/methods.rs"));
include!(concat!(env!("OUT_DIR"), "/dispatch.rs"));

/// The scope of a service method, or `None` for a name no service has.
pub fn scope(method: &str) -> Option<Scope> {
    METHODS.iter().find(|m| m.name == method).map(|m| m.scope)
}

/// Which devices see an event. Events of the host's own window (menus, the updater, file drops,
/// OS appearance) stay on the host, and an unlisted event goes nowhere.
pub fn event_scope(name: &str) -> Scope {
    match name {
        "agent.updated"
        | "attention.updated"
        | "briefing.updated"
        | "chat.mode_changed"
        | "escalation.raised"
        | "escalation.resolved"
        | "inbox.updated"
        | "machines.changed"
        | "permission.requested"
        | "permission.resolved"
        | "pr.removed"
        | "pr.updated"
        | "question.answered"
        | "question.asked"
        | "session.delta"
        | "session.step"
        | "session.turn_end"
        | "session.user"
        | "workspace.chat_tab"
        | "workspace.deleted"
        | "workspace.removed"
        | "workspace.updated" => Scope::Phone,
        "agent.step"
        | "artifact.created"
        | "artifact.presented"
        | "bundles.changed"
        | "cursor.install"
        | "findings.updated"
        | "github.branch_rules"
        | "lsp.exit"
        | "lsp.message"
        | "notify"
        | "pr.comment"
        | "provider.usage"
        | "prs.synced"
        | "resource.updated"
        | "save.due"
        | "session.compact"
        | "session.context_usage"
        | "session.fallback"
        | "session.notice"
        | "session.thinking"
        | "session.tool_input"
        | "session.tool_result"
        | "settings.updated"
        | "term.busy"
        | "term.data"
        | "term.detached"
        | "term.exit"
        | "term.idle"
        | "term.open"
        | "workspace.event"
        | "workspace.file_index"
        | "workspace.fs_changed" => Scope::Desktop,
        _ => Scope::None,
    }
}
