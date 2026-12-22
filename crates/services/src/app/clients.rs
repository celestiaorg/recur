//! The per-client half of the services: what a connected client is looking at,
//! watching and attached to. The service traits' own focus, watch and terminal
//! calls are the in-process client.

use std::sync::Arc;

use base64::Engine as _;
use recur_engine::clients::ClientId;

use super::{AppServices, err};
use crate::{Error, Result};

/// See [`AppServices::clients`]. Calls for a dropped client do nothing (or
/// fail, when they have something to return).
#[derive(Clone)]
pub struct Clients(Arc<AppServices>);

impl AppServices {
    /// The clients viewing this process.
    pub fn clients(&self) -> Clients {
        Clients(self.me())
    }
}

impl Clients {
    /// A window opened in this process: the in-process client counts as
    /// focused until it reports otherwise. Never called by a headless host.
    pub fn register_window(&self) {
        self.0.engine.register_window();
    }

    /// A new client, unfocused and watching nothing.
    pub fn connect(&self) -> ClientId {
        self.0.engine.connect_client()
    }

    /// Forgets a client: its focus, watch and terminal attachments.
    pub fn drop_client(&self, client: ClientId) {
        self.0.engine.drop_client(client);
        self.0.term.detach_viewer(client.viewer());
    }

    /// The client's window became key or lost key status.
    pub fn set_app_focused(&self, client: ClientId, focused: bool) {
        self.0.engine.set_app_focused(client, focused);
        let _rt = self.0.handle.enter();
        if focused && client != ClientId::IN_PROCESS {
            self.0.refresh_watched_index(client);
        }
    }

    /// The workspace chat tab the client shows; an empty id or code clears.
    pub fn set_chat_focus(&self, client: ClientId, workspace_id: &str, code: &str) {
        self.0
            .engine
            .set_workspace_chat_focus(client, workspace_id, code);
    }

    /// The Ask Recur tab the client shows.
    pub fn set_app_chat_focus(&self, client: ClientId, visible: bool, code: &str) {
        self.0.engine.set_app_chat_focus(client, visible, code);
    }

    /// A modal covers the client's chat.
    pub fn set_chat_ui_occluded(&self, client: ClientId, occluded: bool) {
        self.0.engine.set_chat_ui_occluded(client, occluded);
    }

    /// Some client really shows this chat to its human.
    pub fn looking_at(&self, workspace_id: &str, code: &str) -> bool {
        self.0.engine.is_chat_focused(workspace_id, code)
    }

    /// Makes `workspace_id` the one workspace the client watches ("" stops).
    pub fn watch_workspace(&self, client: ClientId, workspace_id: &str) {
        let _rt = self.0.handle.enter();
        self.0.engine.watch_workspace(client, workspace_id);
    }

    /// Stops watching `workspace_id` unless the client watches another by now.
    pub fn unwatch_workspace(&self, client: ClientId, workspace_id: &str) {
        self.0.engine.unwatch_workspace(client, workspace_id);
    }

    /// Attaches the client to a terminal and returns its replay (base64 raw
    /// VT). Output then arrives as `term.data` events whose `viewer` is
    /// [`ClientId::viewer`].
    pub fn attach_terminal(&self, client: ClientId, id: &str) -> Result<String> {
        let replay = self.0.term.attach(client.viewer(), id).map_err(err)?;
        // Checked after attaching, so a drop that raced this call either
        // detached it already or is seen here.
        if !self.0.engine.client_connected(client) {
            let _ = self.0.term.detach(client.viewer(), id);
            return Err(Error::new("the client is no longer connected"));
        }
        Ok(base64::engine::general_purpose::STANDARD.encode(replay))
    }

    pub fn detach_terminal(&self, client: ClientId, id: &str) -> Result<()> {
        self.0.term.detach(client.viewer(), id).map_err(err)
    }

    /// The client parsed `n` more bytes of the terminal's output.
    pub fn ack_terminal(&self, client: ClientId, id: &str, n: i64) -> Result<()> {
        self.0
            .term
            .ack(client.viewer(), id, n.max(0) as usize)
            .map_err(err)
    }
}
