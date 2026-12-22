//! What each client of this process looks at on other machines: its window, and the devices it
//! serves. A machine knows them as viewers of the one connection this process has to it.

use std::sync::Arc;

use async_trait::async_trait;
use recur_domain::machine_of;
use recur_services::app::ClientId;
use recur_services::events::MachinesChanged;
use recur_services::{AppEvent, Error, Result};

use super::remote::Remote;
use super::{Focus, Router, WINDOW};
use crate::hooks::ClientHooks;

impl Router {
    pub(super) fn look(&self, viewer: u64, f: impl FnOnce(&mut Focus)) {
        {
            let mut focus = self.focus.lock();
            let focus = focus.entry(viewer).or_default();
            focus.calls += 1;
            f(focus);
        }
        self.remotes().iter().for_each(|r| r.wake());
    }

    pub(super) fn focus_app(&self, viewer: u64, focused: bool) {
        self.focus.lock().entry(viewer).or_default().app = focused;
        self.remotes().iter().for_each(|r| r.wake());
    }

    pub(super) fn look_at(&self, viewer: u64, workspace_id: &str, code: &str) {
        self.look(viewer, |f| {
            f.chat = (workspace_id.to_owned(), code.to_owned());
        });
    }

    pub(super) fn unwatch(&self, viewer: u64, workspace_id: &str) {
        self.look(viewer, |f| {
            if f.watched == workspace_id {
                f.watched.clear();
            }
        });
    }

    /// Workspaces are at another machine now: what its clients look at is for that one to know,
    /// and what they show of it is read again.
    pub(super) fn moved(&self) {
        let moved = self.seats.take_moved();
        if moved.is_empty() {
            return;
        }
        for f in self.focus.lock().values_mut() {
            // Sent again, so that the machine that has it now counts it as seen.
            f.calls += u64::from(moved.contains(&f.chat.0));
        }
        self.remotes().iter().for_each(|r| r.wake());
        let (chat, watched) = {
            let focus = self.focus.lock();
            let f = focus.get(&WINDOW);
            f.map(|f| (f.chat.clone(), f.watched.clone()))
                .unwrap_or_default()
        };
        if moved.contains(&chat.0) || moved.contains(&watched) {
            let me = self.me.upgrade();
            self.handle.spawn(async move {
                let Some(me) = me else { return };
                let here = |id: &str| me.place_of(id).is_none();
                let (id, code) = match here(&chat.0) {
                    true => (chat.0.as_str(), chat.1.as_str()),
                    false => ("", ""),
                };
                let _ = me.local.workspaces.set_workspace_chat_focus(id, code).await;
                let id = if here(&watched) { &watched } else { "" };
                let _ = me.local.workspaces.watch_workspace(id).await;
            });
        }
        for id in moved {
            self.publish(AppEvent::MachinesChanged(MachinesChanged {
                machine: self.place_of(&id).unwrap_or_default(),
                rows: true,
                workspace_id: id,
                ..Default::default()
            }));
        }
    }

    fn terminals_machine(&self, id: &str) -> Option<Result<Arc<Remote>>> {
        let key = machine_of(id)?;
        let gone = || Error::new("that machine was removed");
        Some(self.remote(key).ok_or_else(gone))
    }

    /// `None` for a terminal of this machine.
    pub(super) async fn attach(&self, viewer: u64, id: &str) -> Option<Result<String>> {
        Some(match self.terminals_machine(id)? {
            Err(e) => Err(e),
            Ok(r) => {
                let at = (viewer, id.to_owned());
                // Before the call: a connection lost meanwhile attaches again.
                r.attached.lock().insert(at.clone());
                let replay = async { r.as_viewer(viewer)?.terminal.attach_terminal(id).await };
                let replay = replay.await;
                if replay.is_err() && r.connected() {
                    r.attached.lock().remove(&at);
                }
                replay
            }
        })
    }

    pub(super) async fn detach(&self, viewer: u64, id: &str) -> Option<Result<()>> {
        let r = match self.terminals_machine(id)? {
            Err(_) => return Some(Ok(())),
            Ok(r) => r,
        };
        r.attached.lock().remove(&(viewer, id.to_owned()));
        let done = async { r.as_viewer(viewer)?.terminal.detach_terminal(id).await };
        Some(done.await)
    }
}

/// The clients of a server over a router: this machine's share goes to its own hooks.
pub(crate) struct RouterHooks {
    pub router: Arc<Router>,
    pub local: Arc<dyn ClientHooks>,
}

impl RouterHooks {
    fn here(&self, workspace_id: &str) -> bool {
        self.router.place_of(workspace_id).is_none()
    }
}

#[async_trait]
impl ClientHooks for RouterHooks {
    fn connect(&self) -> ClientId {
        self.local.connect()
    }

    async fn set_app_focused(&self, client: ClientId, focused: bool) -> Result<()> {
        self.router.focus_app(client.viewer(), focused);
        self.local.set_app_focused(client, focused).await
    }

    async fn set_chat_focus(&self, client: ClientId, workspace_id: &str, code: &str) -> Result<()> {
        self.router.look_at(client.viewer(), workspace_id, code);
        let (id, code) = match self.here(workspace_id) {
            true => (workspace_id, code),
            false => ("", ""),
        };
        self.local.set_chat_focus(client, id, code).await
    }

    async fn set_app_chat_focus(&self, client: ClientId, visible: bool, code: &str) -> Result<()> {
        self.router.look(client.viewer(), |f| {
            f.app_chat = visible.then(|| code.to_owned());
        });
        let visible = visible && machine_of(code).is_none();
        let code = if visible { code } else { "" };
        self.local.set_app_chat_focus(client, visible, code).await
    }

    async fn set_chat_ui_occluded(&self, client: ClientId, occluded: bool) -> Result<()> {
        self.router.look(client.viewer(), |f| f.occluded = occluded);
        self.local.set_chat_ui_occluded(client, occluded).await
    }

    async fn watch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()> {
        self.router.look(client.viewer(), |f| {
            f.watched = workspace_id.to_owned();
        });
        let id = if self.here(workspace_id) {
            workspace_id
        } else {
            ""
        };
        self.local.watch_workspace(client, id).await
    }

    async fn unwatch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()> {
        self.router.unwatch(client.viewer(), workspace_id);
        match self.here(workspace_id) {
            true => self.local.unwatch_workspace(client, workspace_id).await,
            false => Ok(()),
        }
    }

    async fn attach_terminal(&self, client: ClientId, id: &str) -> Result<String> {
        match self.router.attach(client.viewer(), id).await {
            Some(replay) => replay,
            None => self.local.attach_terminal(client, id).await,
        }
    }

    async fn detach_terminal(&self, client: ClientId, id: &str) -> Result<()> {
        match self.router.detach(client.viewer(), id).await {
            Some(done) => done,
            None => self.local.detach_terminal(client, id).await,
        }
    }

    async fn ack_terminal(&self, client: ClientId, id: &str, n: i64) -> Result<()> {
        match self.router.terminals_machine(id) {
            Some(r) => {
                let s = r?.as_viewer(client.viewer())?;
                s.terminal.ack_terminal(id, n).await
            }
            None => self.local.ack_terminal(client, id, n).await,
        }
    }

    fn looking_at(&self, workspace_id: &str, code: &str) -> bool {
        self.local.looking_at(workspace_id, code) || {
            let focus = self.router.focus.lock();
            focus.values().any(|f| {
                f.app
                    && !f.occluded
                    && (f.chat.0.as_str(), f.chat.1.as_str()) == (workspace_id, code)
            })
        }
    }

    async fn drop_client(&self, client: ClientId) {
        let viewer = client.viewer();
        self.router.focus.lock().remove(&viewer);
        for r in self.router.remotes() {
            r.attached.lock().retain(|(v, _)| *v != viewer);
            r.wake();
        }
        self.local.drop_client(client).await;
    }
}
