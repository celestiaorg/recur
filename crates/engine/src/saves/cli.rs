//! A sandbox's saves carry its native CLIs' sessions (`docs/places.md`, Sandboxes): before a take
//! they are copied below the workspace's folder (`cli/<chat>/…` and `cli/<chat>.handle`), which
//! a save carries, and a box that imports a save puts them back where the CLI keeps them, so its
//! chats resume instead of starting from the transcript.

use std::path::Path;

use recur_agent::login::files_below;

use super::take::safe_id;
use crate::Engine;

pub(super) const CLI: &str = "cli";

impl Engine {
    /// Copies the sessions of the workspace's native chats below its folder. Only in a sandbox.
    pub(super) fn keep_cli_sessions(&self, id: &str) {
        if self.sandbox.get().is_none() {
            return;
        }
        let folder = self.data_dir.join("workspaces").join(id).join(CLI);
        for s in self.store.sessions_for_loop(id).unwrap_or_default() {
            if s.provider_session_ref.is_empty() || !safe_id(&s.id) {
                continue;
            }
            let p = self.providers.for_id(&s.provider);
            let Some((root, files)) = p.and_then(|p| p.session_files(&s.provider_session_ref))
            else {
                continue;
            };
            if files.is_empty() {
                continue;
            }
            for f in files {
                if let Ok(rel) = f.strip_prefix(&root) {
                    copy_changed(&f, &folder.join(&s.id).join(rel));
                }
            }
            let handle = folder.join(format!("{}.handle", s.id));
            if let Err(e) = std::fs::write(&handle, &s.provider_session_ref) {
                tracing::warn!("saves: {}: {e}", handle.display());
            }
        }
    }

    /// Puts the CLI sessions a save carried back where their CLIs keep them, and has the chats
    /// resume with them. Only in a sandbox.
    pub(super) fn restore_cli_sessions(&self, id: &str) {
        if self.sandbox.get().is_none() {
            return;
        }
        let folder = self.data_dir.join("workspaces").join(id).join(CLI);
        for s in self.store.sessions_for_loop(id).unwrap_or_default() {
            let Ok(handle) = std::fs::read_to_string(folder.join(format!("{}.handle", s.id)))
            else {
                continue;
            };
            let Some(p) = self.providers.for_id(&s.provider) else {
                continue;
            };
            let Some((root, _)) = p.session_files("") else {
                continue;
            };
            let from = folder.join(&s.id);
            for f in files_below(&from) {
                if let Ok(rel) = f.strip_prefix(&from)
                    && !root.join(rel).exists()
                {
                    copy_changed(&f, &root.join(rel));
                }
            }
            let handle = handle.trim();
            if p.session_files(handle).is_none_or(|(_, f)| f.is_empty()) {
                continue;
            }
            let resumed = self.store.update_session_ref(&s.id, handle).and_then(|()| {
                self.store
                    .patch_session_config_merge(&s.id, r#"{"forkInject":null}"#)
            });
            if let Err(e) = resumed {
                tracing::warn!("saves: chat {}: {e}", s.id);
            }
        }
    }
}

/// Copies `from` to `to` unless it is there at the same length (sessions only grow).
fn copy_changed(from: &Path, to: &Path) {
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    if len(from) == len(to) {
        return;
    }
    let copied = to
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::copy(from, to));
    if let Err(e) = copied {
        tracing::warn!("saves: {}: {e}", to.display());
    }
}
