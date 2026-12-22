//! What a pane needs from the session layer: the `TerminalService` calls a pane makes
//! (`AttachTerminal`, `DetachTerminal`, `AckTerminal`, `WriteTerminal`, `ResizeTerminal`,
//! `ClearTerminal`). Implemented for [`recur_term::Manager`]; the app can wrap the services layer
//! instead.

use futures::future::{BoxFuture, FutureExt as _, ready};

pub type BackendCall<T = ()> = BoxFuture<'static, T>;

/// Session calls a terminal pane makes. Making one may block briefly (a PTY write, an ioctl), so
/// the view makes them off the UI thread; waiting for one holds no thread.
pub trait TerminalBackend: Send + Sync + 'static {
    /// Starts streaming and returns the raw VT replay to repaint from.
    fn attach(&self, id: &str) -> BackendCall<Result<Vec<u8>, String>>;
    /// Stops streaming without touching the shell.
    fn detach(&self, id: &str) -> BackendCall;
    /// The client parsed `n` more bytes.
    fn ack(&self, id: &str, n: usize) -> BackendCall;
    /// Keystrokes, pasted text, mouse reports and terminal replies.
    fn write(&self, id: &str, data: &[u8]) -> BackendCall;
    fn resize(&self, id: &str, cols: u16, rows: u16) -> BackendCall;
    /// Drops the replay ring after the user clears the screen.
    fn clear_replay(&self, id: &str) -> BackendCall;
    /// How many writes may be under way at once. More than one only where writes keep the order
    /// they were started in.
    fn writes_in_flight(&self, _id: &str) -> usize {
        1
    }
}

// The pane ignored every failure but attach (`.catch(() => {})`): the only realistic cause is the
// session already being gone.
impl TerminalBackend for recur_term::Manager {
    fn attach(&self, id: &str) -> BackendCall<Result<Vec<u8>, String>> {
        let replay = recur_term::Manager::attach(self, crate::view::IN_PROCESS, id);
        ready(replay.map_err(|e| e.to_string())).boxed()
    }

    fn detach(&self, id: &str) -> BackendCall {
        let _ = recur_term::Manager::detach(self, crate::view::IN_PROCESS, id);
        ready(()).boxed()
    }

    fn ack(&self, id: &str, n: usize) -> BackendCall {
        let _ = recur_term::Manager::ack(self, crate::view::IN_PROCESS, id, n);
        ready(()).boxed()
    }

    fn write(&self, id: &str, data: &[u8]) -> BackendCall {
        let _ = recur_term::Manager::write(self, id, data);
        ready(()).boxed()
    }

    fn resize(&self, id: &str, cols: u16, rows: u16) -> BackendCall {
        let _ = recur_term::Manager::resize(self, id, i32::from(cols), i32::from(rows));
        ready(()).boxed()
    }

    fn clear_replay(&self, id: &str) -> BackendCall {
        let _ = recur_term::Manager::clear_replay(self, id);
        ready(()).boxed()
    }
}
