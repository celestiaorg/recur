//! The listener a host serves: the phone page, `POST /pair`, `GET /health` and the WebSocket at
//! `/ws`.

mod conn;
mod relay;
pub(crate) use conn::{DROP_VIEWER, SET_APP_FOCUSED};
mod memory;
pub(crate) mod model;
mod outbox;
mod p2p;
pub(crate) mod phone;
pub use p2p::Relay;
pub(crate) use p2p::builder as p2p_builder;
mod ports;
mod throttle;
mod uploads;
mod web;

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::Mutex;
use recur_services::{AppEvent, Services};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::blocks::block;
use crate::client::Ws;
use crate::devices::{Device, DeviceKind, Devices, PairError, random_hex};
use crate::hooks::ClientHooks;
use crate::listen::check_listen;
use crate::methods::{Scope, event_scope};
use crate::protocol::{HostFrame, PROTOCOL, PairRequest, Position, View, text};
use crate::push::Push;
use crate::router::{RawEvent, Router, RouterHooks};
use conn::Conn;
use memory::Memory;
pub use model::BoxAgents;
use throttle::Throttle;

const MAX_CONNECTIONS: usize = 256;
/// WebSockets that have not said hello.
const MAX_UNAUTHENTICATED: usize = 32;
const MAX_PAIR_BODY: usize = 4096;
/// The largest frame before a client has shown its token.
const MAX_HELLO: usize = 16 * 1024;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// What a ring entry costs besides its frame.
const ENTRY_OVERHEAD: usize = 64;

/// What the server keeps in memory and accepts; tests shrink these.
#[derive(Debug, Clone)]
pub struct Limits {
    /// The event ring.
    pub ring_bytes: usize,
    /// One client's outbound queue; larger than the ring, so a replay fits.
    pub outbox_bytes: usize,
    /// Finished calls remembered per client, and their bytes.
    pub remembered_calls: usize,
    pub remembered_bytes: usize,
    /// Calls in flight per device.
    pub running_calls: usize,
    pub upload_bytes: u64,
    /// Failed pairing or token attempts from one address in a minute.
    pub failures: u32,
    /// Push to any endpoint, also plain http and private addresses.
    pub push_anywhere: bool,
    /// How often the host pings, and how long it waits to hear anything back. An HTTP
    /// connection that does not become a WebSocket lasts no longer either.
    pub ping: Duration,
    pub idle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ring_bytes: 8 << 20,
            outbox_bytes: 16 << 20,
            remembered_calls: 256,
            remembered_bytes: 8 << 20,
            running_calls: 256,
            upload_bytes: 64 << 20,
            failures: 10,
            push_anywhere: false,
            ping: Duration::from_secs(20),
            idle: Duration::from_secs(60),
        }
    }
}

pub struct Options {
    /// `None` serves only the Manager this machine dials.
    pub listen: Option<SocketAddr>,
    /// Listen beyond loopback and the tailnet, unencrypted.
    pub allow_unencrypted: bool,
    /// The host's display name.
    pub name: String,
    /// The app version, shown to clients.
    pub app: String,
    pub data_dir: PathBuf,
    pub limits: Limits,
    /// Serves every machine it has too ([`View::All`]).
    pub router: Option<Arc<Router>>,
    /// A sandbox's engine and model tunnel ([`BoxAgents`]).
    pub agents: Option<BoxAgents>,
    /// Phones reach the host over iroh too, through these relays; only while it listens.
    pub relay: Option<Relay>,
}

/// A running listener. Dropping it without [`Server::stop`] also stops it.
pub struct Server {
    addr: SocketAddr,
    hubs: Hubs,
    tasks: TaskTracker,
    p2p: Option<iroh::Endpoint>,
}

/// This machine's services, and with a router the merged ones that a phone sees.
#[derive(Clone)]
struct Hubs {
    own: Arc<Hub>,
    merged: Option<Arc<Hub>>,
}

impl Hubs {
    fn each(&self) -> impl Iterator<Item = &Arc<Hub>> {
        std::iter::once(&self.own).chain(&self.merged)
    }
}

/// An event as sent, and who may have it.
struct Entry {
    seq: u64,
    scope: Scope,
    /// The managed machine it is of.
    place: Option<String>,
    /// Only this client (an LSP frame).
    only: Option<String>,
    /// The workspace, chat and owner chat a `session.*` event streams.
    chat: Option<(String, String, String)>,
    frame: Utf8Bytes,
}

impl Entry {
    fn for_conn(&self, c: &Conn) -> bool {
        c.device.kind.may(self.scope)
            && (self.place.is_none() || c.view == View::All)
            && self.only.as_ref().is_none_or(|o| *o == c.client_key)
            && self.chat.as_ref().is_none_or(|chat| c.streams(chat))
    }
}

/// The workspace, chat and owner chat of a `session.*` payload. A specialist streams to the
/// chat it works for too.
fn streamed_chat(name: &str, data: &serde_json::Value) -> Option<(String, String, String)> {
    let field = |k: &str| data[k].as_str().unwrap_or_default().to_owned();
    name.starts_with("session.")
        .then(|| (field("workspaceId"), field("code"), field("ownerCode")))
}

#[derive(Default)]
struct Live {
    seq: u64,
    ring: VecDeque<Entry>,
    ring_bytes: usize,
    /// The last event that fell out of the ring.
    dropped: u64,
    conns: HashMap<u64, Arc<Conn>>,
    next_conn: u64,
    /// The blocks being streamed: the event that last said a block's text, and the text.
    blocks: HashMap<String, (u64, String)>,
    /// The client that opened each LSP session.
    lsp: HashMap<String, String>,
}

impl Live {
    /// Empties a ring entry. Its sequence number stays, so the ring has no gaps.
    fn supersede(&mut self, seq: u64) {
        let Some(at) = self.ring.front().and_then(|f| seq.checked_sub(f.seq)) else {
            return;
        };
        if let Some(e) = usize::try_from(at)
            .ok()
            .and_then(|at| self.ring.get_mut(at))
        {
            self.ring_bytes -= e.frame.len();
            e.frame = Utf8Bytes::default();
        }
    }
}

/// What every connection of the server shares.
struct Common {
    devices: Arc<Devices>,
    opts: Options,
    throttle: Throttle,
    /// `None` when nothing listens: no phone can be there.
    push: Option<Arc<Push>>,
    hello: Semaphore,
    stop: CancellationToken,
    /// Some client asked for the managed machines, so their events are kept.
    relaying: AtomicBool,
}

/// Everything the connections to one set of services share.
struct Hub {
    common: Arc<Common>,
    services: Services,
    hooks: Arc<dyn ClientHooks>,
    epoch: String,
    live: Mutex<Live>,
    /// Some client was here: until then nothing is kept, and whoever comes first has missed
    /// nothing.
    used: AtomicBool,
    memory: Memory,
}

impl std::ops::Deref for Hub {
    type Target = Common;

    fn deref(&self) -> &Common {
        &self.common
    }
}

impl Server {
    pub async fn start(
        services: Services,
        devices: Arc<Devices>,
        hooks: Arc<dyn ClientHooks>,
        opts: Options,
    ) -> io::Result<Self> {
        let listener = match opts.listen {
            None => None,
            Some(addr) => {
                check_listen(addr, opts.allow_unencrypted).map_err(io::Error::other)?;
                let bound = TcpListener::bind(addr).await;
                Some(
                    bound
                        .map_err(|e| io::Error::new(e.kind(), format!("listen on {addr}: {e}")))?,
                )
            }
        };
        let addr = match &listener {
            Some(l) => l.local_addr()?,
            None => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        };
        let l = opts.limits.clone();
        let push = match &listener {
            Some(_) => Some(Arc::new(Push::open(
                &opts.data_dir,
                &devices,
                &opts.name,
                l.push_anywhere,
            )?)),
            None => None,
        };
        let router = opts.router.clone();
        if let Some(a) = &opts.agents {
            a.start();
        }
        let common = Arc::new(Common {
            throttle: Throttle::new(l.failures),
            hello: Semaphore::new(MAX_UNAUTHENTICATED),
            stop: CancellationToken::new(),
            relaying: AtomicBool::new(false),
            push,
            devices,
            opts,
        });
        let hub = |services: Services, hooks: Arc<dyn ClientHooks>| {
            Arc::new(Hub {
                common: Arc::clone(&common),
                memory: Memory::new(l.remembered_calls, l.remembered_bytes, l.running_calls),
                epoch: random_hex(8),
                live: Mutex::default(),
                used: AtomicBool::new(false),
                services,
                hooks,
            })
        };
        let hubs = match &router {
            None => Hubs {
                own: hub(services, hooks),
                merged: None,
            },
            Some(router) => {
                let merged = RouterHooks {
                    router: Arc::clone(router),
                    local: Arc::clone(&hooks),
                };
                let all = router.services();
                let mut own = services;
                own.manager = all.manager.clone();
                Hubs {
                    own: hub(own, hooks),
                    merged: Some(hub(all, Arc::new(merged))),
                }
            }
        };
        let tasks = TaskTracker::new();
        for hub in hubs.each() {
            tasks.spawn(pump(Arc::clone(hub)));
        }
        if let Some(router) = &router {
            let hub = Arc::downgrade(&hubs.own);
            router.on_relay(move |ev| hub.upgrade().is_some_and(|h| h.relay(ev)));
            let hub = Arc::downgrade(&hubs.own);
            router.set_looks(move |place, w| {
                hub.upgrade().is_some_and(|h| relay::looks_at(&h, place, w))
            });
            tasks.spawn(relay::follow(Arc::clone(&hubs.own), Arc::clone(router)));
        }
        if let Some(push) = &common.push {
            let shown = hubs.merged.as_ref().unwrap_or(&hubs.own);
            tasks.spawn(Arc::clone(push).run(
                shown.services.clone(),
                {
                    let hubs = hubs.clone();
                    move |w: &str, c: &str| relay::looking(&hubs, w, c)
                },
                Arc::clone(&common.devices),
                common.stop.clone(),
            ));
        }
        let mut p2p = None;
        if let Some(listener) = listener {
            if let Some(relay) = &hubs.own.opts.relay {
                let key = hubs.own.devices.iroh_key()?;
                // The listener serves without it, as before there was one.
                match p2p::start(hubs.clone(), relay, key, &tasks).await {
                    Ok(ep) => p2p = Some(ep),
                    Err(e) => tracing::warn!("remote: {e}"),
                }
            }
            tasks.spawn(accept(hubs.clone(), listener, tasks.clone()));
        }
        Ok(Self {
            addr,
            hubs,
            tasks,
            p2p,
        })
    }

    /// Where it listens, if it does.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Where a phone reaches it over iroh, if it can: the NodeId, and the direct addresses when
    /// it uses no relay.
    pub fn p2p(&self) -> Option<iroh::EndpointAddr> {
        self.p2p.as_ref().map(iroh::Endpoint::addr)
    }

    /// Serves this machine's own services to the Manager it is offered to, until the
    /// connection ends.
    pub(crate) async fn serve_manager(&self, ws: Ws, manager: Device) {
        conn::serve_manager(Arc::clone(&self.hubs.own), ws, manager).await;
    }

    pub fn connections(&self) -> usize {
        self.hubs.each().map(|h| h.live.lock().conns.len()).sum()
    }

    /// Closes the listener and every connection, and waits for their cleanup. Calls in flight
    /// keep running.
    pub async fn stop(self) {
        self.hubs.own.stop.cancel();
        self.tasks.close();
        if tokio::time::timeout(STOP_TIMEOUT, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!("remote: connections were still closing");
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.hubs.own.stop.cancel();
    }
}

/// Numbers every event, keeps it for replay and sends it to who may have it.
async fn pump(hub: Arc<Hub>) {
    let mut events = hub.services.subscribe();
    let mut revoked = hub.devices.revocations();
    loop {
        tokio::select! {
            () = hub.stop.cancelled() => return,
            changed = revoked.changed() => {
                if changed.is_err() {
                    return;
                }
                for c in hub.live.lock().conns.values() {
                    if !c.manager && !hub.devices.exists(&c.device.id) {
                        c.refuse("this device was revoked");
                    }
                }
            }
            ev = events.recv() => {
                let Some(ev) = ev else { return };
                hub.event(&ev);
            }
        }
    }
}

impl Hub {
    fn event(&self, ev: &AppEvent) {
        if event_scope(ev.name()) == Scope::None || !self.used.load(Ordering::Acquire) {
            return;
        }
        let viewer = match ev {
            AppEvent::Term(
                recur_term::Event::Data { viewer, .. } | recur_term::Event::Detached { viewer, .. },
            ) => Some(*viewer),
            _ => None,
        };
        self.send(&RawEvent {
            place: "",
            name: ev.name(),
            data: &ev.payload(),
            viewer,
        });
    }

    /// An event of this machine, or of a managed one (`place`).
    fn send(&self, ev: &RawEvent) {
        let scope = event_scope(ev.name);
        if scope == Scope::None {
            return;
        }
        let place = (!ev.place.is_empty()).then(|| ev.place.to_owned());
        if matches!(ev.name, "term.data" | "term.detached") {
            // Output without a viewer is of this process's own window.
            let Some(to) = ev.viewer else { return };
            let found = {
                let live = self.live.lock();
                let mut conns = live.conns.values();
                conns.find_map(|c| Some((Arc::clone(c), c.client_of(to)?)))
            };
            let id = ev.data["id"].as_str().unwrap_or_default();
            let Some((conn, viewer)) = found else { return };
            let terminal = (place.clone(), viewer, id.to_owned());
            if !conn.views(&terminal) {
                return;
            }
            let frame = text(&HostFrame::Event {
                seq: None,
                name: ev.name.to_owned(),
                data: ev.data.clone(),
                more: false,
                place,
                viewer,
            });
            let taken = conn.terminal_data(&terminal, frame.into());
            if ev.name == "term.detached" {
                conn.terminal_detached(&terminal);
            } else if !taken {
                // What it shows has a gap: it attaches again for the replay.
                conn.terminal_detached(&terminal);
                let gone = text(&HostFrame::Event {
                    seq: None,
                    name: "term.detached".to_owned(),
                    data: serde_json::json!({ "id": id }),
                    more: false,
                    place: terminal.0,
                    viewer,
                });
                if !conn.outbox.event(gone.into()) {
                    conn.close();
                }
            }
            return;
        }
        let data = ev.data;
        let mut live = self.live.lock();
        let session = || lsp_session(place.as_deref(), data["id"].as_str().unwrap_or_default());
        let only = match ev.name {
            "lsp.message" => Some(live.lsp.get(&session()).cloned().unwrap_or_default()),
            "lsp.exit" => Some(live.lsp.remove(&session()).unwrap_or_default()),
            _ => None,
        };
        // An LSP session no client opened belongs to the host's own window.
        if only.as_ref().is_some_and(String::is_empty) {
            return;
        }
        live.seq += 1;
        let seq = live.seq;
        let frame = |data, more| -> Utf8Bytes {
            text(&HostFrame::Event {
                seq: Some(seq),
                name: ev.name.to_owned(),
                data,
                more,
                place: place.clone(),
                viewer: None,
            })
            .into()
        };
        let block = block(ev.name, data).map(|(key, open)| (format!("{}\n{key}", ev.place), open));
        let tail = block.as_ref().and_then(|(key, open)| {
            let old = live.blocks.remove(key);
            let whole = data["text"].as_str().unwrap_or_default();
            if *open {
                live.blocks.insert(key.clone(), (seq, whole.to_owned()));
            }
            let (since, had) = old.filter(|_| *open)?;
            let added = whole.strip_prefix(&*had)?;
            // Whoever replays the old event replays this one, which says more.
            live.supersede(since);
            let mut data = data.clone();
            data["text"] = added.into();
            Some((since, frame(data, true)))
        });
        let entry = Entry {
            seq,
            scope,
            only,
            chat: streamed_chat(ev.name, data),
            frame: frame(data.clone(), false),
            place: place.clone(),
        };
        for c in live.conns.values().filter(|c| entry.for_conn(c)) {
            let had = block
                .as_ref()
                .and_then(|(key, open)| c.sent(key, *open, seq));
            let frame = match &tail {
                Some((since, frame)) if had == Some(*since) => frame,
                _ => &entry.frame,
            };
            match &place {
                Some(place) if !c.outbox.event_of(place, frame.clone()) => {
                    // Whole again the next time.
                    if let Some((key, _)) = &block {
                        c.sent(key, false, seq);
                    }
                }
                None if !c.outbox.event(frame.clone()) => c.close(),
                _ => {}
            }
        }
        live.ring_bytes += entry.frame.len() + ENTRY_OVERHEAD;
        live.ring.push_back(entry);
        while live.ring_bytes > self.opts.limits.ring_bytes {
            let Some(old) = live.ring.pop_front() else {
                break;
            };
            live.ring_bytes -= old.frame.len() + ENTRY_OVERHEAD;
            live.dropped = old.seq;
        }
    }

    /// Adds a connection that has been told `welcome`, replaying what it missed. Replay and
    /// registration are one step, so no event falls between them.
    fn join(&self, conn: &Arc<Conn>, welcome: impl FnOnce(u64) -> String, last: Option<&Position>) {
        let mut live = self.live.lock();
        self.used.store(true, Ordering::Release);
        for old in live.conns.values() {
            if old.client_key == conn.client_key {
                old.close();
            }
        }
        let mut sent = conn.outbox.event(welcome(live.seq).into());
        if let Some(last) = last {
            let replay =
                last.epoch == self.epoch && last.seq >= live.dropped && last.seq <= live.seq;
            if replay {
                for e in live.ring.iter().filter(|e| e.seq > last.seq) {
                    if e.for_conn(conn) && !e.frame.is_empty() {
                        sent &= conn.outbox.event(e.frame.clone());
                    }
                }
            } else {
                sent &= conn.outbox.event(
                    text(&HostFrame::Resync {
                        seq: live.seq,
                        place: None,
                    })
                    .into(),
                );
            }
        }
        if conn.view == View::All {
            sent &= self.send_managed(conn);
        }
        if !sent {
            conn.close();
        }
        live.conns.insert(conn.id, Arc::clone(conn));
    }

    /// The live connection of a client, which may be newer than the one its call came on.
    fn connection(&self, client_key: &str) -> Option<Arc<Conn>> {
        let live = self.live.lock();
        live.conns
            .values()
            .filter(|c| c.client_key == client_key)
            .max_by_key(|c| c.id)
            .cloned()
    }
}

/// An LSP session's id among every machine's.
fn lsp_session(place: Option<&str>, id: &str) -> String {
    match place {
        Some(p) => recur_domain::on_machine(p, id),
        None => id.to_owned(),
    }
}

async fn accept(hubs: Hubs, listener: TcpListener, tasks: TaskTracker) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            () = hubs.own.stop.cancelled() => return,
            a = listener.accept() => a,
        };
        let (stream, peer) = match accepted {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("remote: accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let ip = peer.ip().to_canonical();
        let hubs = hubs.clone();
        let spawn = tasks.clone();
        tasks.spawn(async move {
            let slot = Arc::new(slot);
            let hub = Arc::clone(&hubs.own);
            let svc = {
                hyper::service::service_fn(move |req| {
                    let (hubs, spawn, slot) = (hubs.clone(), spawn.clone(), Arc::clone(&slot));
                    async move {
                        let mut reply = route(hubs, spawn, slot, ip, req).await;
                        web::secure(reply.headers_mut());
                        Ok::<_, Infallible>(reply)
                    }
                })
            };
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades();
            tokio::select! {
                () = hub.stop.cancelled() => {}
                // Also ends a client that does not read its answers.
                _ = tokio::time::timeout(hub.opts.limits.idle, conn) => {}
            }
        });
    }
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, body: &serde_json::Value) -> Reply {
    let mut r = Response::new(Full::new(Bytes::from(body.to_string())));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

fn refuse(status: StatusCode, error: &str) -> Reply {
    reply(status, &serde_json::json!({ "error": error }))
}

async fn route(
    hubs: Hubs,
    tasks: TaskTracker,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    ip: IpAddr,
    req: Request<Incoming>,
) -> Reply {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/health") => reply(
            StatusCode::OK,
            &serde_json::json!({ "product": "recur", "protocol": PROTOCOL }),
        ),
        (&Method::POST, "/pair") => pair(&hubs.own, ip, req).await,
        // `mise run dev:phone`: the page pairs itself, since each workspace has its own data dir
        // and port. A loopback `Host` keeps a DNS-rebound site from asking.
        (&Method::GET, "/dev/pair")
            if web::dev_dir().is_some() && ip.is_loopback() && loopback_host(req.headers()) =>
        {
            match hubs.own.devices.new_code(DeviceKind::Phone) {
                Ok(code) => reply(StatusCode::OK, &serde_json::json!({ "code": code })),
                Err(e) => refuse(StatusCode::TOO_MANY_REQUESTS, &e),
            }
        }
        (&Method::GET, "/ws") => upgrade(hubs, tasks, slot, ip, req, Door::Clients),
        (&Method::GET, "/runner") if hubs.own.opts.router.is_some() => {
            upgrade(hubs, tasks, slot, ip, req, Door::Machines)
        }
        (&Method::GET, path) => {
            web::get(path).unwrap_or_else(|| refuse(StatusCode::NOT_FOUND, "not found"))
        }
        _ => refuse(StatusCode::NOT_FOUND, "not found"),
    }
}

fn loopback_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let name = if host.ends_with(']') {
        host
    } else {
        host.rsplit_once(':').map_or(host, |(name, _)| name)
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
    )
}

/// A browser may connect only from the page this host served: the `Origin` it sends must be the
/// host it asked for. Other clients send no `Origin`.
fn origin_ok(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let (default_port, authority) = match origin.split_once("://") {
        Some(("http", a)) => (":80", a),
        Some(("https", a)) => (":443", a),
        _ => return false,
    };
    let bare = |s: &str| {
        s.strip_suffix(default_port)
            .unwrap_or(s)
            .to_ascii_lowercase()
    };
    host.is_some_and(|h| bare(h) == bare(authority))
}

async fn pair(hub: &Hub, ip: IpAddr, req: Request<Incoming>) -> Reply {
    if !origin_ok(req.headers()) {
        return refuse(StatusCode::FORBIDDEN, "wrong origin");
    }
    let body = Limited::new(req.into_body(), MAX_PAIR_BODY).collect();
    let Ok(Ok(body)) = tokio::time::timeout(HEADER_TIMEOUT, body).await else {
        return refuse(StatusCode::BAD_REQUEST, "unreadable request");
    };
    let (status, answer) = pair_answer(hub, ip, &body.to_bytes());
    reply(status, &answer)
}

/// The answer to a pairing request, over HTTP or iroh.
fn pair_answer(hub: &Hub, ip: IpAddr, body: &[u8]) -> (StatusCode, serde_json::Value) {
    let error = |status, e: &str| (status, serde_json::json!({ "error": e }));
    if hub.throttle.locked(ip) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed attempts; wait a minute",
        );
    }
    let Ok(req) = serde_json::from_slice::<PairRequest>(body) else {
        return error(StatusCode::BAD_REQUEST, "expected {code, name, kind}");
    };
    match hub.devices.pair(&req, &hub.opts.name) {
        Ok(paired) => match serde_json::to_value(paired) {
            Ok(v) => (StatusCode::OK, v),
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        },
        Err(PairError::Code) => {
            hub.throttle.failed(ip);
            error(
                StatusCode::FORBIDDEN,
                &format!(
                    "That code is wrong or expired. Make a new one on {}.",
                    hub.opts.name
                ),
            )
        }
        Err(PairError::Request(e)) => error(StatusCode::BAD_REQUEST, e),
        Err(PairError::Store(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// Who is served on a WebSocket.
enum Door {
    Clients,
    /// Machines that connect by themselves; this process is their client.
    Machines,
}

fn upgrade(
    hubs: Hubs,
    tasks: TaskTracker,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    ip: IpAddr,
    mut req: Request<Incoming>,
    door: Door,
) -> Reply {
    if !origin_ok(req.headers()) {
        return refuse(StatusCode::FORBIDDEN, "wrong origin");
    }
    let has = |name: header::HeaderName, want: &str| {
        req.headers()
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case(want))
    };
    let key = req.headers().get(header::SEC_WEBSOCKET_KEY).cloned();
    let (true, true, true, Some(key)) = (
        has(header::CONNECTION, "upgrade"),
        has(header::UPGRADE, "websocket"),
        has(header::SEC_WEBSOCKET_VERSION, "13"),
        key,
    ) else {
        return refuse(StatusCode::BAD_REQUEST, "expected a WebSocket upgrade");
    };
    let on_upgrade = hyper::upgrade::on(&mut req);
    tasks.spawn(async move {
        let Ok(io) = on_upgrade.await else { return };
        let io: Box<dyn crate::client::Io> = Box::new(TokioIo::new(io));
        let ws =
            WebSocketStream::from_raw_socket(io, Role::Server, Some(ws_config(MAX_HELLO))).await;
        match door {
            Door::Clients => conn::run(hubs, ws, ip).await,
            Door::Machines => conn::machine(hubs, ws, ip, slot).await,
        }
    });
    let mut r = Response::new(Full::default());
    *r.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let h = r.headers_mut();
    h.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    if let Ok(v) = HeaderValue::from_str(&derive_accept_key(key.as_bytes())) {
        h.insert(header::SEC_WEBSOCKET_ACCEPT, v);
    }
    r
}

fn ws_config(max: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(max))
        .max_frame_size(Some(max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let check = |origin: Option<&str>, host: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            if let Some(o) = origin {
                h.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
            }
            origin_ok(&h)
        };
        assert!(check(None, "127.0.0.1:7391"));
        assert!(check(Some("http://127.0.0.1:7391"), "127.0.0.1:7391"));
        assert!(check(Some("https://mac.tail.ts.net"), "mac.tail.ts.net"));
        assert!(check(
            Some("https://mac.tail.ts.net"),
            "mac.tail.ts.net:443"
        ));
        for bad in [
            "https://evil.example",
            "http://127.0.0.1:80",
            "null",
            "file://127.0.0.1:7391",
        ] {
            assert!(!check(Some(bad), "127.0.0.1:7391"), "{bad}");
        }
    }

    #[test]
    fn loopback_hosts() {
        let check = |host: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            loopback_host(&h)
        };
        for good in [
            "127.0.0.1:7395",
            "localhost:7395",
            "LocalHost",
            "[::1]:7395",
            "[::1]",
        ] {
            assert!(check(good), "{good}");
        }
        for bad in [
            "evil.example:7395",
            "127.0.0.1.evil.example",
            "localhost.evil:7395",
        ] {
            assert!(!check(bad), "{bad}");
        }
        assert!(!loopback_host(&HeaderMap::new()));
    }
}
