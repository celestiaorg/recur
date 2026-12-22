//! The clients viewing this engine (the desktop window, remote connections).
//! Focus and the watched workspace are per client: a chat is seen while any
//! one of them is really looking at it.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::Engine;
use crate::attention::ChatFocus;

/// One connected client. Process-local and never reused, so a late call for
/// a dropped client finds nothing to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(u64);

impl ClientId {
    /// The process's own window. Always known, unfocused until a window
    /// registers.
    pub const IN_PROCESS: ClientId = ClientId(0);

    /// A client no one else is.
    pub fn mint() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The client as a terminal viewer.
    pub fn viewer(self) -> recur_term::ViewerId {
        self.0
    }
}

impl Engine {
    /// The process opened a window: until it reports otherwise, assume it is
    /// the key window.
    pub fn register_window(&self) {
        if let Some(f) = self.chat_focus.lock().get_mut(&ClientId::IN_PROCESS) {
            f.app_focused = true;
        }
    }

    /// A new client, unfocused.
    pub fn connect_client(&self) -> ClientId {
        let id = ClientId::mint();
        self.chat_focus.lock().insert(id, ChatFocus::default());
        id
    }

    pub fn client_connected(&self, client: ClientId) -> bool {
        self.chat_focus.lock().contains_key(&client)
    }

    /// Forgets a client: its focus and its watch. The in-process client only
    /// goes back to unfocused.
    pub fn drop_client(&self, client: ClientId) {
        {
            let mut clients = self.chat_focus.lock();
            if client == ClientId::IN_PROCESS {
                clients.insert(client, ChatFocus::default());
            } else {
                clients.remove(&client);
            }
        }
        self.watch_workspace(client, "");
    }
}
