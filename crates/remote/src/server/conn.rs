//! One client's connection: hello, its calls, what it watches, and cleanup when it goes.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use recur_services::api::EnsureResult;
use recur_services::app::ClientId;
use recur_services::machines::VERSIONS_DIFFER;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;

use super::memory::Begin;
use super::outbox::Outbox;
use super::phone;
use super::ports;
use super::relay;
use super::uploads::Uploads;
use super::{Hub, Hubs};
use crate::client::Ws;
use crate::devices::{Device, DeviceKind, random_hex};
use crate::hooks::ClientHooks;
use crate::methods::{Scope, dispatch, scope};
use crate::protocol::{
    Args, CHUNK, CallError, ClientFrame, DialIn, ErrorCode, HostFrame, MAX_FRAME, PROTOCOL,
    Position, View, Welcome, proof, text, unseal,
};
use crate::secrets;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a refused client has to read why.
const CLOSE_GRACE: Duration = Duration::from_secs(1);
const MAX_CLIENT_ID: usize = 64;
const MAX_PENDING_OPS: usize = 256;
/// Streaming text a client has rendered at once.
const MAX_RENDERING: usize = 4;
/// Message images a client has fetched at once.
const MAX_IMAGING: usize = 2;

/// Not a service method: the in-process window sets app focus directly.
pub(crate) const SET_APP_FOCUSED: &str = "client.set_app_focused";
/// Not a service method: a viewer of the caller's is gone.
pub(crate) const DROP_VIEWER: &str = "client.drop_viewer";
/// A Manager's own clients that look at this machine.
const MAX_VIEWERS: usize = 256;

/// Calls that set this connection's own state. They run in order, on every send.
pub(super) fn per_client(method: &str) -> bool {
    matches!(
        method,
        SET_APP_FOCUSED
            | DROP_VIEWER
            | "workspaces.set_workspace_chat_focus"
            | "workspaces.set_chat_ui_occluded"
            | "workspaces.watch_workspace"
            | "workspaces.unwatch_workspace"
            | "briefing.set_app_chat_focus"
            | "terminal.attach_terminal"
            | "terminal.detach_terminal"
            | "terminal.ack_terminal"
    )
}

/// What a call must stay in order with.
fn lane(method: &str, args: &Args) -> Option<String> {
    match method {
        "terminal.write_terminal" | "terminal.resize_terminal" | "lsp.write_lsp" => {
            Some(args.str("id").to_owned())
        }
        m if starts_in_order(m) => {
            let (ws, code) = (args.str("workspace_id"), args.str("code"));
            Some(format!("{m}:{ws}:{code}"))
        }
        _ => None,
    }
}

/// A message's call lasts as long as its turn, so the next waits only until it has started.
fn starts_in_order(method: &str) -> bool {
    matches!(
        method,
        "workspaces.send_workspace_message" | "briefing.send_app_message" | "phone.send"
    )
}

/// simplify: the engine does not say when a message has its place in the chat's queue, so one that
/// took longer than this may be overtaken by the next of the same burst. A ticket taken before the
/// call is spawned would close that.
const START: Duration = Duration::from_millis(100);

/// A terminal of a machine (a managed one's key), as one of the connection's clients sees it.
pub(super) type Terminal = (Option<String>, Option<u64>, String);

/// What a connection looks at on managed machines, for pushes.
#[derive(Default)]
pub(super) struct Looks {
    pub app: bool,
    pub occluded: bool,
    /// The machine, workspace and chat.
    pub chat: Option<(String, String, String)>,
}

pub(super) struct Conn {
    pub id: u64,
    pub device: Device,
    pub view: View,
    /// The Manager this machine dialed: no paired device, and it sees this machine only.
    pub manager: bool,
    /// `<device>/<client>`: the same client reconnecting has the same key.
    pub client_key: String,
    pub hook: ClientId,
    pub client: String,
    pub outbox: Outbox,
    /// Its streams, and what they have to send.
    pub streams: crate::ports::Streams,
    pub bulk: crate::ports::Queue,
    /// Connections being opened for its streams.
    pub connecting: tokio::sync::Semaphore,
    closed: CancellationToken,
    /// The caller's own clients, when it has several.
    viewers: Mutex<HashMap<u64, ClientId>>,
    /// The calls for each managed machine, in order.
    pub places: Mutex<HashMap<String, mpsc::Sender<relay::Item>>>,
    /// The clients that managed machines were told of.
    pub relayed: Mutex<HashSet<u64>>,
    pub looks: Mutex<Looks>,
    /// Attached terminals; `Some` holds output back until the attach reply is queued.
    pub terminals: Mutex<HashMap<Terminal, Option<Vec<Utf8Bytes>>>>,
    /// The chat it shows. A phone gets no other chat's stream.
    chat: Mutex<Option<(String, String)>>,
    /// The event that last said each open block's text here.
    blocks: Mutex<HashMap<String, u64>>,
    refused: Mutex<Option<String>>,
    rendering: Arc<tokio::sync::Semaphore>,
    imaging: Arc<tokio::sync::Semaphore>,
    /// One chunked reply at a time: a resent call and its first run may both answer.
    chunked: tokio::sync::Mutex<()>,
}

impl Conn {
    pub fn closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    pub fn close(&self) {
        self.closed.cancel();
        self.outbox.close();
        self.bulk.close();
        self.streams.reset("the connection ended");
    }

    /// Closes the connection after telling the client why, and not to come back.
    pub fn refuse(&self, why: &str) {
        *self.refused.lock() = Some(why.to_owned());
        self.close();
    }

    pub fn streams(&self, (ws, code, owner): &(String, String, String)) -> bool {
        self.device.kind == DeviceKind::Desktop
            || self
                .chat
                .lock()
                .as_ref()
                .is_some_and(|(w, c)| w == ws && (c == code || c == owner))
    }

    /// Notes that event `seq` says a block's text; returns the one before that did.
    pub fn sent(&self, block: &str, open: bool, seq: u64) -> Option<u64> {
        let mut blocks = self.blocks.lock();
        if open {
            blocks.insert(block.to_owned(), seq)
        } else {
            blocks.remove(block)
        }
    }

    /// The client `to` stands for, when it is this connection or one of its viewers.
    pub fn client_of(&self, to: u64) -> Option<Option<u64>> {
        if self.hook.viewer() == to {
            return Some(None);
        }
        let viewers = self.viewers.lock();
        let found = viewers.iter().find(|(_, c)| c.viewer() == to);
        found.map(|(v, _)| Some(*v))
    }

    /// The client a call is for: the connection, or one of its viewers.
    pub fn client_for(
        &self,
        hooks: &dyn ClientHooks,
        viewer: Option<u64>,
    ) -> Result<ClientId, CallError> {
        let Some(v) = viewer else {
            return Ok(self.hook);
        };
        let mut viewers = self.viewers.lock();
        if !viewers.contains_key(&v) && viewers.len() >= MAX_VIEWERS {
            return Err(CallError::new(ErrorCode::Busy, "too many viewers"));
        }
        Ok(*viewers.entry(v).or_insert_with(|| hooks.connect()))
    }

    pub fn views(&self, terminal: &Terminal) -> bool {
        self.terminals.lock().contains_key(terminal)
    }

    /// The host gave up on this viewer: it may attach again.
    pub fn terminal_detached(&self, terminal: &Terminal) {
        self.terminals.lock().remove(terminal);
    }

    /// False when a managed machine's output is dropped.
    pub fn terminal_data(&self, terminal: &Terminal, frame: Utf8Bytes) -> bool {
        let mut terminals = self.terminals.lock();
        let sent = match (terminals.get_mut(terminal), &terminal.0) {
            (None, _) => return true,
            (Some(Some(held)), _) => {
                held.push(frame);
                held.len() <= MAX_PENDING_OPS
            }
            (Some(None), Some(place)) => self.outbox.event_of(place, frame),
            (Some(None), None) => self.outbox.event(frame),
        };
        if !sent && terminal.0.is_none() {
            self.close();
        }
        sent
    }

    /// The replay is queued: lets the terminal's output follow it.
    pub fn attached(&self, terminal: &Terminal) {
        let mut terminals = self.terminals.lock();
        let Some(slot) = terminals.get_mut(terminal) else {
            return;
        };
        let held = slot.take().unwrap_or_default();
        let sent = held.into_iter().all(|f| match &terminal.0 {
            Some(place) => self.outbox.event_of(place, f),
            None => self.outbox.event(f),
        });
        if !sent && terminal.0.is_none() {
            self.close();
        }
    }

    pub async fn reply(&self, id: u64, body: &str) {
        if body.len() <= CHUNK {
            let frame = format!("{{\"type\":\"reply\",\"id\":{id},{}", &body[1..]);
            self.outbox.reply(frame.into()).await;
            return;
        }
        let _turn = self.chunked.lock().await;
        let mut rest = body;
        while !rest.is_empty() {
            let mut at = CHUNK.min(rest.len());
            while !rest.is_char_boundary(at) {
                at -= 1;
            }
            let (data, tail) = rest.split_at(at);
            rest = tail;
            let part = HostFrame::Part {
                id,
                data: data.to_owned(),
                last: rest.is_empty(),
            };
            self.outbox.reply(text(&part).into()).await;
            if self.closed.is_cancelled() {
                return;
            }
        }
    }

    /// Replies without holding up the reader.
    pub fn reply_soon(self: &Arc<Self>, id: u64, body: Arc<str>) {
        let conn = Arc::clone(self);
        tokio::spawn(async move { conn.reply(id, &body).await });
    }

    pub fn fail(self: &Arc<Self>, id: u64, e: CallError) {
        self.reply_soon(id, body(Err(e)));
    }
}

/// A reply's JSON: `{"ok":…}` or `{"error":…}`.
pub(super) fn body(r: Result<String, CallError>) -> Arc<str> {
    match r {
        Ok(json) => format!("{{\"ok\":{json}}}").into(),
        Err(e) => format!("{{\"error\":{}}}", text(&e)).into(),
    }
}

struct Hello {
    device: Device,
    client: String,
    last: Option<Position>,
    view: View,
    runner: Option<DialIn>,
}

async fn first_frame(ws: &mut Ws) -> Option<ClientFrame> {
    match tokio::time::timeout(HELLO_TIMEOUT, ws.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str(&t).ok(),
        _ => None,
    }
}

/// The client's hello, or why it is refused and whether trying again can help.
async fn hello(hub: &Hub, ws: &mut Ws, ip: IpAddr) -> Result<Hello, (String, bool)> {
    let refuse = |message: String, retry| Err((message, retry));
    let unpaired = || {
        if hub.throttle.locked(ip) {
            return Err(("too many failed attempts; wait a minute".into(), true));
        }
        hub.throttle.failed(ip);
        let e = "this device is not paired with the host, or was revoked";
        Err((e.into(), false))
    };
    let mut frame = first_frame(ws).await;
    let mut proved = None;
    if let Some(ClientFrame::Prove { key, nonce }) = &frame {
        let Some(hash) = hub.devices.token_hash(key) else {
            return unpaired();
        };
        let mine = random_hex(16);
        let reply = HostFrame::Proof {
            proof: proof(&hash, nonce, &mine),
            nonce: mine.clone(),
        };
        if ws.send(Message::text(text(&reply))).await.is_err() {
            return refuse("expected hello".into(), true);
        }
        proved = Some((hash, nonce.clone(), mine));
        frame = first_frame(ws).await;
    }
    let Some(ClientFrame::Hello {
        protocol,
        app,
        token,
        client,
        last,
        view,
        runner,
    }) = frame
    else {
        return refuse("expected hello".into(), true);
    };
    check_protocol(hub, protocol, &app)?;
    // A paired device is let in even when its address is locked out: every client behind ssh or
    // `tailscale serve` has the same one.
    let device = match &proved {
        Some((hash, theirs, mine)) => {
            unseal(&token, hash, theirs, mine).and_then(|t| hub.devices.authenticate(&t))
        }
        None => hub.devices.authenticate(&token),
    };
    let Some(device) = device else {
        return unpaired();
    };
    check_client(&client)?;
    Ok(Hello {
        device,
        client,
        last,
        view,
        runner,
    })
}

fn check_protocol(hub: &Hub, protocol: u32, app: &str) -> Result<(), (String, bool)> {
    if protocol == PROTOCOL {
        return Ok(());
    }
    let side = if protocol < PROTOCOL {
        format!("update Recur on this device (it is {app})")
    } else {
        format!("update Recur on {} (it is {})", hub.opts.name, hub.opts.app)
    };
    Err((format!("{VERSIONS_DIFFER}: {side}."), false))
}

fn check_client(client: &str) -> Result<(), (String, bool)> {
    let valid = (1..=MAX_CLIENT_ID).contains(&client.len())
        && client
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(("bad client id".into(), false))
    }
}

async fn refuse(mut ws: Ws, message: String, retry: bool) {
    let refused = HostFrame::Refused { message, retry };
    let _ = tokio::time::timeout(CLOSE_GRACE, async {
        let _ = ws.send(Message::text(text(&refused))).await;
        let _ = ws.close(None).await;
    })
    .await;
}

/// The hello of a paired device, or the connection is refused.
async fn let_in(hub: &Hub, mut ws: Ws, ip: IpAddr) -> Option<(Ws, Hello)> {
    let hello = {
        let _slot = hub.hello.try_acquire().ok()?;
        tokio::select! {
            () = hub.stop.cancelled() => return None,
            h = hello(hub, &mut ws, ip) => h,
        }
    };
    match hello {
        Ok(h) => Some((ws, h)),
        Err((message, retry)) => {
            refuse(ws, message, retry).await;
            None
        }
    }
}

/// A machine that connects by itself: once it is let in, this process is the client.
pub(super) async fn machine(
    hubs: Hubs,
    ws: Ws,
    ip: IpAddr,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
) {
    // Held as long as the connection is.
    let _slot = slot;
    let hub = &hubs.own;
    let Some(router) = &hub.opts.router else {
        return;
    };
    let Some((mut ws, hello)) = let_in(hub, ws, ip).await else {
        return;
    };
    let Some(who) = hello
        .runner
        .filter(|_| hello.device.kind == DeviceKind::Desktop)
    else {
        return refuse(ws, "this device may not be a machine here".into(), false).await;
    };
    let incoming = match router.dialing(&hello.device.id, &who).await {
        Ok(i) => i,
        Err((why, retry)) => return refuse(ws, why, retry).await,
    };
    let welcome = text(&HostFrame::Welcome(hub.welcome(
        &hello.device,
        View::Own,
        0,
        false,
    )));
    if ws.send(Message::text(welcome)).await.is_err() {
        return;
    }
    // It says nothing more until it is spoken to, so nothing read is lost.
    let ws = WebSocketStream::from_raw_socket(
        ws.into_inner(),
        Role::Server,
        Some(crate::client::host_config()),
    )
    .await;
    let over = incoming.put(ws);
    // Revoked between the token check and here.
    router.revoked();
    tokio::select! {
        () = over.cancelled() => {}
        () = hub.stop.cancelled() => incoming.hang_up(),
    }
}

/// Serves the Manager this machine dialed.
pub(super) async fn serve_manager(hub: Arc<Hub>, mut ws: Ws, manager: Device) {
    let first = tokio::select! {
        () = hub.stop.cancelled() => return,
        f = first_frame(&mut ws) => f,
    };
    let Some(ClientFrame::Hello {
        protocol,
        app,
        client,
        last,
        view,
        ..
    }) = first
    else {
        return refuse(ws, "expected hello".into(), true).await;
    };
    if let Err((why, retry)) =
        check_protocol(&hub, protocol, &app).and_then(|()| check_client(&client))
    {
        return refuse(ws, why, retry).await;
    }
    if view != View::Own {
        let why = "a machine shows its Manager itself and nothing else";
        return refuse(ws, why.into(), false).await;
    }
    let hello = Hello {
        device: manager,
        client,
        last,
        view,
        runner: None,
    };
    serve(hub, ws, hello, true).await;
}

pub(super) async fn run(hubs: Hubs, ws: Ws, ip: IpAddr) {
    let Some((ws, mut hello)) = let_in(&hubs.own, ws, ip).await else {
        return;
    };
    // A client sends nothing more before `welcome`, so nothing read is lost.
    let ws = WebSocketStream::from_raw_socket(
        ws.into_inner(),
        Role::Server,
        Some(super::ws_config(MAX_FRAME)),
    )
    .await;
    let hub = match (&hubs.merged, hello.view, hello.device.kind) {
        (Some(merged), View::All, DeviceKind::Phone) => Arc::clone(merged),
        (Some(_), View::All, DeviceKind::Desktop) => {
            hubs.own.relaying.store(true, Ordering::Relaxed);
            Arc::clone(&hubs.own)
        }
        _ => {
            hello.view = View::Own;
            Arc::clone(&hubs.own)
        }
    };
    serve(hub, ws, hello, false).await;
}

async fn serve(hub: Arc<Hub>, ws: Ws, hello: Hello, manager: bool) {
    let Hello {
        device,
        client,
        last,
        view,
        ..
    } = hello;
    let resumed = hub.memory.resume(&device.id, &client);
    let id = {
        let mut live = hub.live.lock();
        live.next_conn += 1;
        live.next_conn
    };
    let client_key = format!("{}/{client}", device.id);
    let conn = Arc::new(Conn {
        id,
        hook: hub.hooks.connect(),
        view,
        manager,
        viewers: Mutex::default(),
        places: Mutex::default(),
        relayed: Mutex::default(),
        looks: Mutex::default(),
        client_key,
        client,
        outbox: Outbox::new(hub.opts.limits.outbox_bytes),
        streams: Default::default(),
        bulk: Default::default(),
        connecting: tokio::sync::Semaphore::new(ports::CONNECTING),
        closed: CancellationToken::new(),
        terminals: Mutex::default(),
        chat: Mutex::default(),
        blocks: Mutex::default(),
        refused: Mutex::default(),
        rendering: Arc::new(tokio::sync::Semaphore::new(MAX_RENDERING)),
        imaging: Arc::new(tokio::sync::Semaphore::new(MAX_IMAGING)),
        chunked: tokio::sync::Mutex::default(),
        device,
    });
    let welcome = |seq| {
        let welcome = hub.welcome(&conn.device, conn.view, seq, resumed);
        text(&HostFrame::Welcome(welcome))
    };
    hub.join(&conn, welcome, last.as_ref());
    // Revoked between the token check and joining.
    if !manager && !hub.devices.exists(&conn.device.id) {
        conn.refuse("this device was revoked");
    }

    let ended = Ended(Arc::clone(&hub), Arc::clone(&conn));
    let (sink, stream) = ws.split();
    let writer = tokio::spawn(write(Arc::clone(&hub), Arc::clone(&conn), sink));
    let (ops_tx, ops_rx) = mpsc::channel(MAX_PENDING_OPS);
    let ops = tokio::spawn(client_ops(Arc::clone(&hub), Arc::clone(&conn), ops_rx));
    tokio::select! {
        () = hub.stop.cancelled() => {}
        () = conn.closed.cancelled() => {}
        () = read(&hub, &conn, stream, ops_tx) => {}
    }
    drop(ended);
    let _ = writer.await;
    let _ = ops.await;
}

/// Closes the connection however it ends: what serves it may be dropped.
struct Ended(Arc<Hub>, Arc<Conn>);

impl Drop for Ended {
    fn drop(&mut self) {
        let Self(hub, conn) = self;
        hub.live.lock().conns.remove(&conn.id);
        conn.close();
        relay::ended(conn);
    }
}

async fn write(hub: Arc<Hub>, conn: Arc<Conn>, mut sink: SplitSink<Ws, Message>) {
    let mut ping = tokio::time::interval(hub.opts.limits.ping);
    ping.tick().await;
    let next = async || {
        tokio::select! {
            biased;
            f = conn.outbox.next() => f.map(Message::Text),
            f = conn.bulk.next() => f.map(Message::Binary),
        }
    };
    loop {
        let sent = tokio::select! {
            // Not cut short mid-frame by a tick: both arms only produce the next message.
            frame = next() => match frame {
                Some(f) => vec![f],
                None => break,
            },
            _ = ping.tick() => {
                let seq = hub.live.lock().seq;
                vec![
                    Message::Ping(Default::default()),
                    Message::text(text(&HostFrame::Tick { seq })),
                ]
            }
        };
        for m in sent {
            let ok = tokio::select! {
                () = conn.closed.cancelled() => false,
                r = sink.send(m) => r.is_ok(),
            };
            if !ok {
                conn.close();
                break;
            }
        }
    }
    let refused = conn.refused.lock().take();
    let _ = tokio::time::timeout(CLOSE_GRACE, async {
        if let Some(message) = refused {
            let frame = HostFrame::Refused {
                message,
                retry: false,
            };
            let _ = sink.send(Message::text(text(&frame))).await;
        }
        let _ = sink.close().await;
    })
    .await;
}

pub(super) struct Op {
    pub id: u64,
    pub method: String,
    pub args: Args,
    pub place: Option<String>,
    pub viewer: Option<u64>,
}

impl Hub {
    /// For a client that is newer.
    fn unknown(&self, method: &str) -> CallError {
        let e = format!(
            "{} runs Recur {}, which cannot do this ({method}). Update it there.",
            self.opts.name, self.opts.app
        );
        CallError::new(ErrorCode::UnknownMethod, e)
    }

    fn welcome(&self, device: &Device, view: View, seq: u64, resumed: bool) -> Welcome {
        Welcome {
            protocol: PROTOCOL,
            app: self.opts.app.clone(),
            machine: self.devices.machine_id(),
            name: self.opts.name.clone(),
            scope: device.kind.as_str().to_owned(),
            epoch: self.epoch.clone(),
            seq,
            resumed,
            view: Some(view),
        }
    }
}

async fn read(hub: &Arc<Hub>, conn: &Arc<Conn>, mut ws: SplitStream<Ws>, ops: mpsc::Sender<Op>) {
    let mut uploads = Uploads::new(&hub.opts.data_dir, hub.opts.limits.upload_bytes);
    loop {
        let Ok(Some(Ok(msg))) = tokio::time::timeout(hub.opts.limits.idle, ws.next()).await else {
            return;
        };
        let frame = match msg {
            Message::Text(t) => serde_json::from_str::<ClientFrame>(&t),
            Message::Binary(b) => {
                ports::receive(hub, conn, &b);
                continue;
            }
            Message::Close(_) => return,
            _ => continue,
        };
        match frame {
            Ok(ClientFrame::Call {
                id,
                method,
                args,
                place,
                viewer,
            }) => {
                let op = Op {
                    id,
                    method,
                    args,
                    place,
                    viewer,
                };
                call(hub, conn, &ops, op);
            }
            Ok(ClientFrame::Upload {
                id,
                name,
                data,
                last,
                place,
            }) => {
                if !conn.device.kind.may(Scope::Desktop) {
                    conn.fail(id, CallError::denied("upload"));
                    continue;
                }
                match uploads.piece(id, &name, &data, last) {
                    Ok(None) => {}
                    Ok(Some(path)) if place.is_some() => {
                        let place = place.unwrap_or_default();
                        tokio::spawn(relay::upload(
                            Arc::clone(hub),
                            Arc::clone(conn),
                            id,
                            place,
                            path,
                        ));
                    }
                    Ok(Some(path)) => {
                        let path = path.to_string_lossy().into_owned();
                        recur_code::allow_external_path(&path);
                        let json = serde_json::json!({ "path": path }).to_string();
                        conn.reply_soon(id, body(Ok(json)));
                    }
                    Err(e) => conn.fail(id, CallError::new(ErrorCode::Service, e.to_string())),
                }
            }
            // A second hello, or a frame this version does not know.
            Ok(ClientFrame::Prove { .. } | ClientFrame::Hello { .. }) | Err(_) => return,
        }
    }
}

fn call(hub: &Arc<Hub>, conn: &Arc<Conn>, ops: &mpsc::Sender<Op>, op: Op) {
    let wanted = match op.method.as_str() {
        SET_APP_FOCUSED => Some(Scope::Phone),
        DROP_VIEWER => Some(Scope::Desktop),
        m if phone::METHODS.contains(&m) => Some(Scope::Phone),
        m => scope(m),
    };
    let id = op.id;
    let Some(wanted) = wanted else {
        return conn.fail(id, hub.unknown(&op.method));
    };
    if !conn.device.kind.may(wanted) {
        return conn.fail(id, CallError::denied(&op.method));
    }
    if conn.device.kind == DeviceKind::Phone
        && let Err(e) = phone::check(&op.method, &op.args)
    {
        return conn.fail(id, e);
    }
    let manages = op.method.starts_with("manager.");
    if manages && (conn.view != View::All || op.place.is_some()) {
        let e = "only a client that uses this machine as its Manager may ask it that";
        return conn.fail(id, CallError::new(ErrorCode::Denied, e));
    }
    if op.place.is_some() {
        return relay::call(hub, conn, op);
    }
    let busy = || CallError::new(ErrorCode::Busy, "too many calls at once; try again");
    if per_client(&op.method) {
        if ops.try_send(op).is_err() {
            conn.fail(id, busy());
        }
        return;
    }
    if op.method == phone::MARKDOWN {
        let (hub, conn) = (Arc::clone(hub), Arc::clone(conn));
        tokio::spawn(async move {
            let Ok(_slot) = Arc::clone(&conn.rendering).try_acquire_owned() else {
                return conn.fail(id, CallError::new(ErrorCode::Busy, "still rendering"));
            };
            let result = execute(hub, conn.client_key.clone(), conn.device.id.clone(), op).await;
            conn.reply(id, &body(result)).await;
        });
        return;
    }
    if op.method == phone::IMAGE || op.method == phone::ARTIFACT {
        let (hub, conn) = (Arc::clone(hub), Arc::clone(conn));
        tokio::spawn(async move {
            let Ok(_slot) = Arc::clone(&conn.imaging).acquire_owned().await else {
                return;
            };
            if conn.closed.is_cancelled() {
                return;
            }
            let result = execute(hub, conn.client_key.clone(), conn.device.id.clone(), op).await;
            conn.reply(id, &body(result)).await;
        });
        return;
    }
    let lane = lane(&op.method, &op.args);
    let (prev, done) = match hub.memory.begin(&conn.device.id, &conn.client, id, lane) {
        Begin::Run(prev, done) => (prev, done),
        Begin::Running => return,
        Begin::Done(result) => return conn.reply_soon(id, result),
        Begin::Forgotten => return conn.fail(id, CallError::outcome_unknown()),
        Begin::Busy => return conn.fail(id, busy()),
    };
    // Detached: the call outlives this connection, and its result goes to whichever connection
    // the client has by then.
    let (hub, device, client, key) = (
        Arc::clone(hub),
        conn.device.id.clone(),
        conn.client.clone(),
        conn.client_key.clone(),
    );
    tokio::spawn(async move {
        if let Some(prev) = prev {
            let _ = prev.await;
        }
        let mut done = done;
        if starts_in_order(&op.method) {
            let done = done.take();
            tokio::spawn(async move {
                tokio::time::sleep(START).await;
                drop(done);
            });
        }
        let run = tokio::spawn(execute(Arc::clone(&hub), key.clone(), device.clone(), op));
        let result = run.await.unwrap_or_else(|e| {
            Err(CallError::new(
                ErrorCode::Internal,
                format!("the call failed on the host: {e}"),
            ))
        });
        drop(done);
        let result = body(result);
        hub.memory.finish(&device, &client, id, Arc::clone(&result));
        if let Some(conn) = hub.connection(&key) {
            conn.reply(id, &result).await;
        }
    });
}

pub(super) async fn execute(
    hub: Arc<Hub>,
    client_key: String,
    device: String,
    op: Op,
) -> Result<String, CallError> {
    let Op {
        method, mut args, ..
    } = op;
    if phone::METHODS.contains(&method.as_str()) {
        let result = phone::run(&hub, &device, &method, args).await?;
        return Ok(result.to_string());
    }
    let settings = &hub.services.settings;
    match method.as_str() {
        "settings.get_settings" => {
            return Ok(text(&secrets::redact(settings.get_settings().await?)));
        }
        "settings.set_settings" => {
            let stored = settings.get_settings().await?;
            let set = secrets::restore(args.take("set")?, &stored);
            let saved = settings.set_settings(&set).await?;
            return Ok(text(&secrets::redact(saved)));
        }
        "settings.test_compatible_provider" => {
            let stored = settings.get_settings().await?;
            args.put(
                "p",
                &secrets::restore_provider(args.clone().take("p")?, &stored),
            )?;
        }
        "settings.test_codex_key" | "settings.test_cursor_key"
            if args.str("api_key") == secrets::REDACTED =>
        {
            let stored = settings.get_settings().await?;
            let key = if method == "settings.test_codex_key" {
                stored.codex_api_key
            } else {
                stored.cursor_api_key
            };
            args.put("api_key", &key)?;
        }
        "lsp.close_lsp" => {
            hub.live.lock().lsp.remove(args.str("id"));
        }
        _ => {}
    }
    let call = dispatch(&hub.services, &method, args).ok_or_else(|| hub.unknown(&method))?;
    let result = call.await?;
    if method == "lsp.ensure_lsp"
        && let Ok(opened) = serde_json::from_str::<EnsureResult>(&result)
    {
        let mut live = hub.live.lock();
        for s in std::iter::once(opened.session).chain(opened.extra) {
            if !s.id.is_empty() {
                live.lsp.insert(s.id, client_key.clone());
            }
        }
    }
    Ok(result)
}

/// Runs the calls that set this connection's state, in order, and clears that state at the end.
async fn client_ops(hub: Arc<Hub>, conn: Arc<Conn>, mut ops: mpsc::Receiver<Op>) {
    while let Some(op) = ops.recv().await {
        if conn.closed.is_cancelled() {
            break;
        }
        let terminal = (op.method == "terminal.attach_terminal")
            .then(|| (None, op.viewer, op.args.str("id").to_owned()));
        let id = op.id;
        let result = client_op(&hub, &conn, op).await;
        let failed = result.is_err();
        conn.reply(id, &body(result)).await;
        if let Some(t) = terminal {
            if failed {
                conn.terminals.lock().remove(&t);
            } else {
                conn.attached(&t);
            }
        }
    }
    drop_client(&hub, &conn, None).await;
    let viewers: Vec<u64> = conn.viewers.lock().keys().copied().collect();
    for v in viewers {
        drop_client(&hub, &conn, Some(v)).await;
    }
}

/// Detaches and forgets one of the connection's clients.
async fn drop_client(hub: &Hub, conn: &Conn, viewer: Option<u64>) {
    let client = match viewer {
        None => Some(conn.hook),
        Some(v) => conn.viewers.lock().remove(&v),
    };
    let Some(client) = client else { return };
    let attached: Vec<Terminal> = {
        let mut terminals = conn.terminals.lock();
        let mine = |t: &&Terminal| t.0.is_none() && t.1 == viewer;
        let ids: Vec<Terminal> = terminals.keys().filter(mine).cloned().collect();
        ids.iter().for_each(|t| {
            terminals.remove(t);
        });
        ids
    };
    for (_, _, id) in attached {
        let _ = hub.hooks.detach_terminal(client, &id).await;
    }
    hub.hooks.drop_client(client).await;
}

async fn client_op(hub: &Hub, conn: &Conn, op: Op) -> Result<String, CallError> {
    let Op {
        method,
        mut args,
        viewer,
        ..
    } = op;
    if method == DROP_VIEWER {
        if viewer.is_some() {
            drop_client(hub, conn, viewer).await;
        }
        return Ok("null".to_owned());
    }
    let hooks = &hub.hooks;
    let me = conn.client_for(hooks.as_ref(), viewer)?;
    match method.as_str() {
        SET_APP_FOCUSED => hooks.set_app_focused(me, args.take("focused")?).await?,
        "workspaces.set_workspace_chat_focus" => {
            let chat = (
                args.str("workspace_id").to_owned(),
                args.str("code").to_owned(),
            );
            if viewer.is_none() {
                *conn.chat.lock() = (!chat.0.is_empty()).then_some(chat);
            }
            hooks
                .set_chat_focus(me, args.str("workspace_id"), args.str("code"))
                .await?;
        }
        "workspaces.set_chat_ui_occluded" => {
            hooks
                .set_chat_ui_occluded(me, args.take("occluded")?)
                .await?;
        }
        "workspaces.watch_workspace" => {
            hooks.watch_workspace(me, args.str("workspace_id")).await?;
        }
        "workspaces.unwatch_workspace" => {
            hooks
                .unwatch_workspace(me, args.str("workspace_id"))
                .await?;
        }
        "briefing.set_app_chat_focus" => {
            let visible = args.take("visible")?;
            if viewer.is_none() {
                // An Ask Recur tab streams as a chat of no workspace.
                let mut chat = conn.chat.lock();
                if visible {
                    *chat = Some((String::new(), args.str("code").to_owned()));
                } else if chat.as_ref().is_some_and(|(ws, _)| ws.is_empty()) {
                    *chat = None;
                }
            }
            hooks
                .set_app_chat_focus(me, visible, args.str("code"))
                .await?;
        }
        "terminal.attach_terminal" => {
            let id = args.str("id");
            conn.terminals
                .lock()
                .insert((None, viewer, id.to_owned()), Some(Vec::new()));
            return Ok(text(&hooks.attach_terminal(me, id).await?));
        }
        "terminal.detach_terminal" => {
            let id = args.str("id");
            conn.terminal_detached(&(None, viewer, id.to_owned()));
            hooks.detach_terminal(me, id).await?;
        }
        _ => {
            let n = args.take("n")?;
            hooks.ack_terminal(me, args.str("id"), n).await?;
        }
    }
    Ok("null".to_owned())
}
