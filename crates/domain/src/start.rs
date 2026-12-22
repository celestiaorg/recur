//! Starting a workspace with its first message, and what a host says it is doing.

use serde::{Deserialize, Serialize};

use crate::{ChatAttachment, Flags};

/// A workspace and what it starts with. Asking again with the same id makes and sends nothing
/// more.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceStart {
    /// A permanent id, so that whoever asks knows it first.
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub base_branch: String,
    /// Of the first chat.
    pub mode: String,
    pub model: String,
    pub flags: Flags,
    pub simplify: Option<bool>,
    pub loop_id: String,
    pub policy_id: String,
    /// The first message as it is sent; empty for none.
    pub text: String,
    /// And as it is shown, when that differs.
    pub display: String,
    pub attachments: Vec<ChatAttachment>,
}

/// What a host does, for whoever decides when it may stop.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Activity {
    /// An agent works, or it waits for something that comes by itself.
    pub working: bool,
    /// A person is waited for.
    pub needs_you: bool,
    /// A call is held open for a person's approval: it ends with the process.
    pub holding: bool,
    /// When a wakeup or a schedule is due, in Unix ms; 0 for none.
    pub next_due: i64,
}
