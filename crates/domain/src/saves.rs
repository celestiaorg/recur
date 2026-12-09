//! Saves of a workspace and who owns it (`docs/places.md`).

use serde::{Deserialize, Serialize};

use crate::serde_util::{is_false, is_zero};

/// What this build writes and the newest it reads.
pub const SAVE_FORMAT: i64 = 1;

/// The base64 in one piece of a part is below the socket's 256 KB frames.
pub const SAVE_PIECE: usize = 128 * 1024;

/// What a machine answers a Manager that moves a workspace, as the error's message: the hold is
/// there and something still runs,
pub const HOLD_WAITS: &str = "the current turn has not ended yet";
/// there is no hold, so nothing is released,
pub const HOLD_NONE: &str = "the workspace is not held for a move";
/// a release goes on,
pub const HOLD_RELEASING: &str = "the workspace is being released already";
/// or it came further after the save that a release names.
pub const SAVE_OLD: &str = "the workspace changed since that save";

/// The highest generation a machine may say by itself: no workspace has that many owners, and
/// what follows must have room.
pub const MAX_GENERATION: i64 = 1 << 40;

const OVER: &str = " of this workspace is over";

/// What a machine answers that knows a later owner.
pub fn generation_is_over(generation: i64) -> String {
    format!("generation {generation}{OVER}")
}

pub fn generation_over(message: &str) -> bool {
    message.ends_with(OVER)
}

/// A machine, by its key and the name it had.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Place {
    pub machine: String,
    pub name: String,
}

/// A workspace another machine owns. This one's copy is read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Released {
    pub to: Place,
    /// Unix ms.
    pub at: i64,
    /// It was recovered elsewhere while this machine was away: work here that came after that
    /// save is not there.
    #[serde(skip_serializing_if = "is_false")]
    pub lost: bool,
}

/// Why a workspace refuses a change. Its text crosses the wire as the error's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Moved(Released),
    Moving,
}

impl Refusal {
    const MOVED: &str = "this workspace is now on ";
    const MOVING: &str = "this workspace is being moved: try again in a moment";

    /// Whether an error message is a refusal.
    pub fn is(message: &str) -> bool {
        message.starts_with(Self::MOVED) || message == Self::MOVING
    }

    /// The place a refusal names.
    pub fn place(message: &str) -> Option<&str> {
        message
            .strip_prefix(Self::MOVED)?
            .split_once(": ")
            .map(|p| p.0)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Moved(r) => {
                let name = if r.to.name.is_empty() {
                    &r.to.machine
                } else {
                    &r.to.name
                };
                let kept = if r.lost {
                    "it was recovered there, and this copy is read-only"
                } else {
                    "this copy is read-only"
                };
                write!(f, "{}{name}: {kept}", Self::MOVED)
            }
            Refusal::Moving => f.write_str(Self::MOVING),
        }
    }
}

/// A part of a save, named by what it holds and addressed by its bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavePart {
    pub name: String,
    pub sha256: String,
    pub size: i64,
}

/// Something a save leaves behind, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SaveSkipped {
    pub path: String,
    pub reason: String,
}

/// The code of a save: commits by object id. Path lists are base64 of NUL-ended raw paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveCode {
    pub object_format: String,
    /// Empty on a detached HEAD.
    pub branch: String,
    /// Empty on an unborn branch.
    pub head: String,
    /// A commit of the index on `head`.
    pub index: String,
    /// A commit of the working tree on `index`.
    pub worktree: String,
    pub base_branch: String,
    pub base: String,
    pub upstream: String,
    pub intent_to_add: String,
    pub assume_unchanged: String,
    pub skip_worktree: String,
    /// The bundle that brings the commits to whoever asked for this manifest; absent when they
    /// had all of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<SavePart>,
}

/// One save.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveManifest {
    pub format: i64,
    /// The database schema the records were read from.
    pub schema: i64,
    pub workspace_id: String,
    pub generation: i64,
    /// Unix ms.
    pub taken_at: i64,
    /// [`SaveMark::mark`] before anything was read.
    pub mark: String,
    /// What the workspace is, without what viewing it changes: two saves with one digest are the
    /// same state.
    pub digest: String,
    /// The workspace's name, for lists of saves.
    pub title: String,
    pub parts: Vec<SavePart>,
    pub code: SaveCode,
    pub skipped: Vec<SaveSkipped>,
}

/// How far a workspace has come: a save is due when `mark` is not the last one saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveMark {
    pub workspace_id: String,
    pub generation: i64,
    pub mark: String,
    /// `turn`, `waiting`, `working` or `change`.
    pub reason: String,
}

/// What a caller of `take_save` already has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveHave {
    /// Parts, by SHA-256.
    pub parts: Vec<String>,
    /// Commits. Everything they reach is assumed to be there.
    pub commits: Vec<String>,
}

/// Proof that the last owner let go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceRelease {
    pub workspace_id: String,
    /// The generation that may be activated.
    pub generation: i64,
    pub to: Place,
    /// The save that was true when it was released.
    pub digest: String,
    /// The last owner is gone: nothing was released, and the newest save goes on.
    #[serde(skip_serializing_if = "is_false")]
    pub recovered: bool,
}

/// An import in progress.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveImport {
    pub workspace_id: String,
    pub digest: String,
    /// Parts still to send, and how much of each is here.
    pub missing: Vec<SavePartLeft>,
    /// Commits the project here has.
    pub commits: Vec<String>,
    /// The worktree is this save's, and the project is set up.
    pub prepared: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavePartLeft {
    pub sha256: String,
    pub size: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub received: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_are_recognized() {
        let moved = Refusal::Moved(Released {
            to: Place {
                machine: "m0123456789ab".into(),
                name: "big box".into(),
            },
            ..Default::default()
        })
        .to_string();
        assert!(Refusal::is(&moved), "{moved}");
        assert_eq!(Refusal::place(&moved), Some("big box"));
        assert!(Refusal::is(&Refusal::Moving.to_string()));
        assert!(!Refusal::is("workspace \"x\" not found"));
        assert_eq!(Refusal::place(&Refusal::Moving.to_string()), None);
    }
}
