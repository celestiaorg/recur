//! A Manager's clients and its machines: a call for a machine goes on to it as it came, and its
//! events come back as it said them.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use recur_services::api::EnsureResult;
use recur_services::machines::{IdKind, MachinesService as _};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::conn::{Conn, DROP_VIEWER, Op, SET_APP_FOCUSED, body, per_client};
use super::memory::Begin;
use super::{Hub, Hubs, lsp_session, phone};
use crate::devices::DeviceKind;
use crate::protocol::{CallError, ErrorCode, HostFrame, Managed, ReplyBody, View, text};
use crate::router::{RawEvent, Router};

/// Calls of one connection on their way to one machine.
const QUEUE: usize = 256;

pub(super) enum Item {
    Call {
        op: Op,
        /// The result is kept for a client that comes back.
        remembered: bool,
    },
    /// The connection is gone.
    Ended(Vec<u64>),
}

impl Hub {
    /// Sends a managed machine's event to the clients that see it. False once the server is gone.
    pub(super) fn relay(&self, ev: &RawEvent) -> bool {
        if self.stop.is_cancelled() {
            return false;
        }
        if self.relaying.load(Ordering::Relaxed) {
            self.send(ev);
        }
        true
    }

    pub(super) fn send_managed(&self, conn: &Conn) -> bool {
        match &self.opts.router {
            Some(router) if conn.device.kind == DeviceKind::Desktop => {
                conn.outbox.event(managed_frame(router.managed()))
            }
            _ => true,
        }
    }
}

fn managed_frame(m: Managed) -> Utf8Bytes {
    text(&HostFrame::Managed(m)).into()
}

/// Tells the clients when the machines change.
pub(super) async fn follow(hub: Arc<Hub>, router: Arc<Router>) {
    let mut changed = router.managed_watch();
    let mut last = Managed::default();
    loop {
        tokio::select! {
            () = hub.stop.cancelled() => return,
            c = changed.changed() => if c.is_err() { return },
        }
        changed.mark_unchanged();
        if !hub.relaying.load(Ordering::Relaxed) {
            continue;
        }
        let now = router.managed();
        if now == last {
            continue;
        }
        let frame = managed_frame(now.clone());
        last = now;
        let live = hub.live.lock();
        for c in live.conns.values().filter(|c| c.view == View::All) {
            if !c.outbox.event(frame.clone()) {
                c.close();
            }
        }
    }
}

pub(super) fn call(hub: &Arc<Hub>, conn: &Arc<Conn>, op: Op) {
    let id = op.id;
    let here_only = phone::METHODS.contains(&op.method.as_str()) || op.method == DROP_VIEWER;
    if conn.view != View::All || conn.device.kind != DeviceKind::Desktop || here_only {
        return conn.fail(id, CallError::denied(&op.method));
    }
    let remembered = !per_client(&op.method);
    let busy = || CallError::new(ErrorCode::Busy, "too many calls at once; try again");
    if remembered {
        match hub.memory.begin(&conn.device.id, &conn.client, id, None) {
            Begin::Run(..) => {}
            Begin::Running => return,
            Begin::Done(result) => return conn.reply_soon(id, result),
            Begin::Forgotten => return conn.fail(id, CallError::outcome_unknown()),
            Begin::Busy => return conn.fail(id, busy()),
        }
    }
    let place = op.place.clone().unwrap_or_default();
    let tx = conn
        .places
        .lock()
        .entry(place.clone())
        .or_insert_with(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            tokio::spawn(queue(Arc::clone(hub), Arc::clone(conn), place, rx));
            tx
        })
        .clone();
    if tx.try_send(Item::Call { op, remembered }).is_err() {
        let e = body(Err(busy()));
        if remembered {
            hub.memory
                .finish(&conn.device.id, &conn.client, id, Arc::clone(&e));
        }
        conn.reply_soon(id, e);
    }
}

/// The connection is gone: its machines forget what it looked at.
pub(super) fn ended(conn: &Conn) {
    let viewers = conn.relayed.lock().drain().collect::<Vec<u64>>();
    for (_, tx) in conn.places.lock().drain() {
        let viewers = viewers.clone();
        tokio::spawn(async move {
            let _ = tx.send(Item::Ended(viewers)).await;
        });
    }
}

/// Sends calls on in the order they came. A machine that does not read holds up only its own.
async fn queue(hub: Arc<Hub>, conn: Arc<Conn>, place: String, mut rx: mpsc::Receiver<Item>) {
    let Some(router) = hub.opts.router.clone() else {
        return;
    };
    while let Some(item) = rx.recv().await {
        let (op, remembered) = match item {
            Item::Call { op, remembered } => (op, remembered),
            Item::Ended(viewers) => {
                if let Ok(client) = router.managed_client(&place) {
                    for v in viewers {
                        client.for_viewer(v).drop_viewer().await;
                    }
                }
                return;
            }
        };
        if !remembered && conn.closed() {
            continue;
        }
        one(&hub, &conn, &router, &place, op, remembered).await;
    }
}

async fn one(
    hub: &Arc<Hub>,
    conn: &Arc<Conn>,
    router: &Arc<Router>,
    place: &str,
    op: Op,
    remembered: bool,
) {
    let Op {
        id,
        method,
        args,
        viewer,
        ..
    } = op;
    let terminal = (Some(place.to_owned()), viewer, args.str("id").to_owned());
    let attach = method == "terminal.attach_terminal";
    match method.as_str() {
        "terminal.attach_terminal" => {
            conn.terminals
                .lock()
                .insert(terminal.clone(), Some(Vec::new()));
        }
        "terminal.detach_terminal" => conn.terminal_detached(&terminal),
        "lsp.close_lsp" => {
            let session = lsp_session(Some(place), args.str("id"));
            hub.live.lock().lsp.remove(&session);
        }
        _ => {}
    }
    if viewer.is_none() {
        conn.looks(place, &method, &args);
    }
    let sent = async {
        let client = router.managed_client(place).map_err(CallError::from)?;
        let to = match remembered {
            true => None,
            false => {
                let to = conn.client_for(hub.hooks.as_ref(), viewer)?.viewer();
                conn.relayed.lock().insert(to);
                Some(to)
            }
        };
        client.relay(&method, args, to).await
    }
    .await;
    let (hub, conn, place) = (Arc::clone(hub), Arc::clone(conn), place.to_owned());
    let finish = async move {
        let result: Arc<str> = match sent {
            Ok(reply) => match reply.await {
                Ok(text) => text.into(),
                Err(e) => body(Err(e)),
            },
            Err(e) => body(Err(e)),
        };
        if method == "lsp.ensure_lsp" {
            opened(&hub, &conn, &place, &result);
        }
        if remembered {
            hub.memory
                .finish(&conn.device.id, &conn.client, id, Arc::clone(&result));
            if let Some(conn) = hub.connection(&conn.client_key) {
                conn.reply(id, &result).await;
            }
            return;
        }
        conn.reply(id, &result).await;
        if attach {
            if result.starts_with("{\"error\"") {
                conn.terminal_detached(&terminal);
            } else {
                conn.attached(&terminal);
            }
        }
    };
    tokio::spawn(finish);
}

/// Its messages go to the client that asked for it.
fn opened(hub: &Hub, conn: &Conn, place: &str, result: &str) {
    let Ok(reply) = serde_json::from_str::<ReplyBody>(result) else {
        return;
    };
    let Ok(opened) = serde_json::from_value::<EnsureResult>(reply.ok) else {
        return;
    };
    let mut live = hub.live.lock();
    for s in std::iter::once(opened.session).chain(opened.extra) {
        if !s.id.is_empty() {
            live.lsp
                .insert(lsp_session(Some(place), &s.id), conn.client_key.clone());
        }
    }
}

/// A file for a machine lands here first, and goes on whole.
pub(super) async fn upload(hub: Arc<Hub>, conn: Arc<Conn>, id: u64, place: String, path: PathBuf) {
    let sent = async {
        let router = hub.opts.router.as_ref();
        let router = router.ok_or_else(|| CallError::denied("upload"))?;
        if conn.view != View::All {
            return Err(CallError::denied("upload"));
        }
        let client = router.managed_client(&place).map_err(CallError::from)?;
        let io = |e: std::io::Error| CallError::new(ErrorCode::Service, e.to_string());
        let bytes = tokio::fs::read(&path).await.map_err(io)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let there = client.upload(&name, &bytes).await?;
        Ok(serde_json::json!({ "path": there }).to_string())
    }
    .await;
    let _ = tokio::fs::remove_file(&path).await;
    conn.reply(id, &body(sent)).await;
}

impl Conn {
    /// Notes what a client looks at on a machine.
    fn looks(&self, place: &str, method: &str, args: &crate::protocol::Args) {
        let flag = |name: &str| args.0.get(name).and_then(|v| v.as_bool()).unwrap_or(false);
        let mut looks = self.looks.lock();
        match method {
            SET_APP_FOCUSED => looks.app = flag("focused"),
            "workspaces.set_chat_ui_occluded" => looks.occluded = flag("occluded"),
            "workspaces.set_workspace_chat_focus" => {
                let (w, code) = (args.str("workspace_id"), args.str("code"));
                if !w.is_empty() {
                    looks.chat = Some((place.to_owned(), w.to_owned(), code.to_owned()));
                } else if looks.chat.as_ref().is_some_and(|c| c.0 == place) {
                    looks.chat = None;
                }
            }
            _ => {}
        }
    }
}

/// Whether an app that has a machine through this one shows a workspace of it.
pub(super) fn looks_at(hub: &Hub, place: &str, workspace: &str) -> bool {
    let live = hub.live.lock();
    live.conns.values().any(|c| {
        let looks = c.looks.lock();
        let shows = looks.chat.as_ref();
        looks.app && !looks.occluded && shows.is_some_and(|(p, w, _)| p == place && w == workspace)
    })
}

/// Whether some client of the server looks at a chat, as its pushes call it.
pub(super) fn looking(hubs: &Hubs, workspace: &str, code: &str) -> bool {
    if hubs.each().any(|h| h.hooks.looking_at(workspace, code)) {
        return true;
    }
    let Some(router) = &hubs.own.opts.router else {
        return false;
    };
    let live = hubs.own.live.lock();
    live.conns.values().any(|c| {
        let looks = c.looks.lock();
        looks.app
            && !looks.occluded
            && looks.chat.as_ref().is_some_and(|(place, w, at)| {
                at == code && router.shown(place, IdKind::Workspace, w) == workspace
            })
    })
}
