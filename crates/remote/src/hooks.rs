//! Focus, watching and terminal attachment belong to a client, not to the host. The server sends
//! those calls here instead of to the service traits, whose methods mean the in-process client.

use async_trait::async_trait;
use recur_services::app::{ClientId, Clients};
use recur_services::{Result, Services};

#[async_trait]
pub trait ClientHooks: Send + Sync + 'static {
    /// A client per connection, so late cleanup for one never clears what its replacement set.
    fn connect(&self) -> ClientId;
    async fn set_app_focused(&self, client: ClientId, focused: bool) -> Result<()>;
    async fn set_chat_focus(&self, client: ClientId, workspace_id: &str, code: &str) -> Result<()>;
    async fn set_app_chat_focus(&self, client: ClientId, visible: bool, code: &str) -> Result<()>;
    async fn set_chat_ui_occluded(&self, client: ClientId, occluded: bool) -> Result<()>;
    async fn watch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()>;
    async fn unwatch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()>;
    /// The replay to paint, base64.
    async fn attach_terminal(&self, client: ClientId, id: &str) -> Result<String>;
    async fn detach_terminal(&self, client: ClientId, id: &str) -> Result<()>;
    async fn ack_terminal(&self, client: ClientId, id: &str, n: i64) -> Result<()>;
    /// Some client's human is looking at this chat.
    fn looking_at(&self, _workspace_id: &str, _code: &str) -> bool {
        false
    }
    /// The connection is gone; its terminals are already detached.
    async fn drop_client(&self, client: ClientId);
}

#[async_trait]
impl ClientHooks for Clients {
    fn connect(&self) -> ClientId {
        Clients::connect(self)
    }

    async fn set_app_focused(&self, client: ClientId, focused: bool) -> Result<()> {
        Clients::set_app_focused(self, client, focused);
        Ok(())
    }

    async fn set_chat_focus(&self, client: ClientId, workspace_id: &str, code: &str) -> Result<()> {
        Clients::set_chat_focus(self, client, workspace_id, code);
        Ok(())
    }

    async fn set_app_chat_focus(&self, client: ClientId, visible: bool, code: &str) -> Result<()> {
        Clients::set_app_chat_focus(self, client, visible, code);
        Ok(())
    }

    async fn set_chat_ui_occluded(&self, client: ClientId, occluded: bool) -> Result<()> {
        Clients::set_chat_ui_occluded(self, client, occluded);
        Ok(())
    }

    async fn watch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()> {
        Clients::watch_workspace(self, client, workspace_id);
        Ok(())
    }

    async fn unwatch_workspace(&self, client: ClientId, workspace_id: &str) -> Result<()> {
        Clients::unwatch_workspace(self, client, workspace_id);
        Ok(())
    }

    async fn attach_terminal(&self, client: ClientId, id: &str) -> Result<String> {
        Clients::attach_terminal(self, client, id)
    }

    async fn detach_terminal(&self, client: ClientId, id: &str) -> Result<()> {
        Clients::detach_terminal(self, client, id)
    }

    async fn ack_terminal(&self, client: ClientId, id: &str, n: i64) -> Result<()> {
        Clients::ack_terminal(self, client, id, n)
    }

    fn looking_at(&self, workspace_id: &str, code: &str) -> bool {
        Clients::looking_at(self, workspace_id, code)
    }

    async fn drop_client(&self, client: ClientId) {
        Clients::drop_client(self, client);
    }
}

/// Every client is the in-process one: for services without an engine (the fakes).
pub struct PassThrough(pub Services);

#[async_trait]
impl ClientHooks for PassThrough {
    fn connect(&self) -> ClientId {
        ClientId::mint()
    }

    /// The service traits have no app focus; the window sets it directly.
    async fn set_app_focused(&self, _: ClientId, _: bool) -> Result<()> {
        Ok(())
    }

    async fn set_chat_focus(&self, _: ClientId, workspace_id: &str, code: &str) -> Result<()> {
        self.0
            .workspaces
            .set_workspace_chat_focus(workspace_id, code)
            .await
    }

    async fn set_app_chat_focus(&self, _: ClientId, visible: bool, code: &str) -> Result<()> {
        self.0.briefing.set_app_chat_focus(visible, code).await
    }

    async fn set_chat_ui_occluded(&self, _: ClientId, occluded: bool) -> Result<()> {
        self.0.workspaces.set_chat_ui_occluded(occluded).await
    }

    async fn watch_workspace(&self, _: ClientId, workspace_id: &str) -> Result<()> {
        self.0.workspaces.watch_workspace(workspace_id).await
    }

    async fn unwatch_workspace(&self, _: ClientId, workspace_id: &str) -> Result<()> {
        self.0.workspaces.unwatch_workspace(workspace_id).await
    }

    async fn attach_terminal(&self, _: ClientId, id: &str) -> Result<String> {
        self.0.terminal.attach_terminal(id).await
    }

    async fn detach_terminal(&self, _: ClientId, id: &str) -> Result<()> {
        self.0.terminal.detach_terminal(id).await
    }

    async fn ack_terminal(&self, _: ClientId, id: &str, n: i64) -> Result<()> {
        self.0.terminal.ack_terminal(id, n).await
    }

    async fn drop_client(&self, _: ClientId) {}
}
