//! The client half: one connection to a host that implements every service trait.

mod transport;

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use recur_services::machines::{CANNOT_MANAGE, MachineState};
use recur_services::{AppEvent, Error, EventHub, Result, Services};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;

use crate::blocks::Blocks;
use crate::devices::random_hex;
use crate::ids::{self, CallRule, Rule};
use crate::place::Place;
use crate::ports::{self, Frame, Open, Queue, Sink, Streams, What};
use crate::protocol::{
    APP_VERSION, Args, CHUNK, CallError, ClientFrame, ErrorCode, HostFrame, MAX_EVENT, Managed,
    PROTOCOL, Position, ReplyBody, View, Welcome, hash, key_id, proof, same, seal, text,
};
use crate::server::{DROP_VIEWER, SET_APP_FOCUSED};

use transport::Accepted;
pub(crate) use transport::{Aim, Dial, Incoming, Io, Ws, host_config, websocket};
pub use transport::{Target, pair, use_iroh_key};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Hosts send something every 20 seconds.
const IDLE: Duration = Duration::from_secs(60);
const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long a call in flight waits for a lost connection to come back.
const OFFLINE_GRACE: Duration = Duration::from_secs(60);
const QUEUE: usize = 64;
/// The largest reply, all its pieces.
const MAX_REPLY: usize = if cfg!(test) { 1 << 20 } else { 512 << 20 };
/// Raw bytes per upload piece, which base64 grows by a third.
const UPLOAD_PIECE: usize = CHUNK / 4 * 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    /// Lost or unreachable; retrying.
    Offline(String),
    /// The host refused this device; nothing is retried.
    Refused(String),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: ConnState,
    /// Counts the times events were missed: reload everything when it changes.
    pub resyncs: u64,
    /// Counts connections: focus, watches and terminal attachments start over with each.
    pub connections: u64,
    /// The host, once it has answered.
    pub host: Option<Welcome>,
}

/// A reply as it came: parsed, or the JSON text of `{"ok":…}` or `{"error":…}`.
enum Answer {
    Body(ReplyBody),
    Text(String),
}

type Waking = futures::future::BoxFuture<'static, std::result::Result<Option<String>, CallError>>;
type Waiting = oneshot::Receiver<std::result::Result<Answer, CallError>>;

struct Pending {
    frame: Utf8Bytes,
    parts: String,
    tx: oneshot::Sender<std::result::Result<Answer, CallError>>,
    /// An upload cannot be resent: its pieces are gone.
    resend: bool,
    /// The reply is passed on and not read.
    raw: bool,
}

#[derive(Default)]
struct Wire {
    pending: BTreeMap<u64, Pending>,
    /// The open connection's queue.
    out: Option<mpsc::Sender<Message>>,
    /// And its streams'.
    bulk: Option<Arc<Queue>>,
}

/// A stream of a connection, and where its frames go.
/// Whether a stream was opened, or why not; `None` until it is known.
type Opening = Arc<Mutex<Option<std::result::Result<(), String>>>>;

#[derive(Clone)]
pub(crate) struct Stream {
    pub id: u32,
    pub out: Arc<Queue>,
}

/// Whose ids and events: the host's own, or those of a machine it manages.
struct Side {
    /// The machine's permanent id and what its ids are here, when they are not its own.
    machine: Option<(String, Arc<Place>)>,
    events: EventHub,
    status: watch::Sender<Status>,
    /// How often events of it alone were missed on the way from its Manager.
    missed: AtomicU64,
}

impl Side {
    fn new(machine: Option<(String, Arc<Place>)>) -> Arc<Self> {
        Arc::new(Self {
            machine,
            events: EventHub::new(),
            status: watch::Sender::new(Status {
                state: ConnState::Connecting,
                resyncs: 0,
                connections: 0,
                host: None,
            }),
            missed: AtomicU64::new(0),
        })
    }

    /// Publishes an event with the ids it has here.
    fn event(&self, name: &str, mut data: Value, viewer: Option<u64>) {
        // A newer host's event has no rule.
        let Some(rule) = ids::event_rule(name) else {
            return;
        };
        let sends = match &self.machine {
            Some((_, place)) => ids::qualify_event(place, rule, &mut data),
            None => true,
        };
        match AppEvent::from_wire(name, data) {
            Ok(ev) if sends => self.events.publish(for_viewer(ev, viewer)),
            // Perhaps it moved there, and only its lists say so.
            Ok(AppEvent::WorkspaceUpdated(_)) => {
                self.events
                    .publish(AppEvent::MachinesChanged(Default::default()));
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("remote: {e}"),
        }
    }
}

/// Terminal output of one of this process's clients.
fn for_viewer(ev: AppEvent, to: Option<u64>) -> AppEvent {
    use recur_term::Event as E;
    let Some(to) = to else { return ev };
    match ev {
        AppEvent::Term(E::Data {
            id, answer, data, ..
        }) => AppEvent::Term(E::Data {
            id,
            viewer: to,
            answer,
            data,
        }),
        AppEvent::Term(E::Detached { id, .. }) => AppEvent::Term(E::Detached { id, viewer: to }),
        ev => ev,
    }
}

/// An event of the host as it came, whole: name, payload, viewer.
pub(crate) type Tap = Box<dyn Fn(&str, &Value, Option<u64>) + Send + Sync>;

/// One connection, shared by the clients that use it.
struct Shared {
    wire: Mutex<Wire>,
    next_id: AtomicU64,
    /// Never used again, so a frame of an old stream is nobody's.
    next_stream: AtomicU32,
    streams: Streams,
    root: Arc<Side>,
    /// The machines a Manager has that this process shows, by key.
    facets: Mutex<BTreeMap<String, Arc<Side>>>,
    managed: watch::Sender<Option<Arc<Managed>>>,
    tap: std::sync::OnceLock<Tap>,
    retry: Notify,
    stop: CancellationToken,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop.cancel();
        self.unplug();
    }
}

/// A host over the wire. Implements every service trait, so [`RemoteClient::services`] is a
/// `Services` like any other.
pub struct RemoteClient {
    shared: Arc<Shared>,
    side: Arc<Side>,
    /// The machine its calls are for, of the host's: [`RemoteClient::facet`].
    via: Option<String>,
    viewer: Option<u64>,
    /// Answers reads while the machine is out of reach.
    saved: Mutex<Option<Arc<dyn Saved>>>,
    /// Has a sandbox run for what a person does in it.
    waker: Mutex<Option<Arc<dyn Waker>>>,
    /// The calls that wait for that, in the order they came.
    woken: Arc<Order>,
}

/// Has a machine that sleeps run, or answers for it.
pub(crate) trait Waker: Send + Sync {
    /// Returns once it runs, or with the answer in the machine's own ids, as JSON, when it need
    /// not run for it; `None` when this call is no reason to wake it.
    fn wake(&self, method: &str, args: &Args) -> Option<Waking>;
}

/// Calls that wait, one after another.
struct Order {
    next: AtomicU64,
    now: watch::Sender<u64>,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            now: watch::Sender::new(0),
        }
    }
}

/// A place in a [`Order`], which the next one waits for.
struct Turn(Arc<Order>, u64);

impl Order {
    fn busy(&self) -> bool {
        *self.now.borrow() < self.next.load(Ordering::Relaxed)
    }

    fn turn(self: &Arc<Self>) -> Turn {
        Turn(Arc::clone(self), self.next.fetch_add(1, Ordering::Relaxed))
    }
}

impl Turn {
    async fn come(&self) {
        let mut now = self.0.now.subscribe();
        let _ = now.wait_for(|n| *n >= self.1).await;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let (queue, mine) = (Arc::clone(&self.0), self.1);
        // One that gives up early does not let a later one go before an earlier one.
        if *queue.now.borrow() >= mine {
            queue.now.send_modify(|n| *n = (*n).max(mine + 1));
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut now = queue.now.subscribe();
                let _ = now.wait_for(|n| *n >= mine).await;
                queue.now.send_modify(|n| *n = (*n).max(mine + 1));
            });
        }
    }
}

/// What is known of a machine's workspaces without it: reads, answered from saves.
pub(crate) trait Saved: Send + Sync {
    /// The answer in the machine's own ids, as JSON, or `None` when no save can say.
    fn read(
        &self,
        method: &str,
        args: &Args,
    ) -> Option<futures::future::BoxFuture<'static, std::result::Result<String, CallError>>>;
}

impl RemoteClient {
    /// Connects to `target` and stays connected until [`RemoteClient::close`] or the last handle
    /// drops. Ids are the host's own.
    pub fn connect(handle: &tokio::runtime::Handle, target: Target, token: String) -> Arc<Self> {
        Self::start(handle, Dial::To(target), token, None, View::Own)
    }

    /// [`RemoteClient::connect`] to the host whose permanent id is `machine_id`, with its ids
    /// prefixed: every id in a result or event carries the machine, and one in an argument must.
    pub fn connect_machine(
        handle: &tokio::runtime::Handle,
        target: Target,
        token: String,
        machine_id: &str,
    ) -> Result<Arc<Self>> {
        let key = recur_domain::machine_key(machine_id)
            .ok_or_else(|| Error::new(format!("{machine_id:?} is not a machine id")))?;
        let place = Arc::new(Place::new(key, Arc::default()));
        let machine = (machine_id.to_owned(), place);
        Ok(Self::start(
            handle,
            Dial::To(target),
            token,
            Some(machine),
            View::Own,
        ))
    }

    /// [`RemoteClient::connect_machine`] for a router, which says what its ids are here.
    pub(crate) fn start(
        handle: &tokio::runtime::Handle,
        dial: Dial,
        token: String,
        machine: Option<(String, Arc<Place>)>,
        view: View,
    ) -> Arc<Self> {
        let side = Side::new(machine);
        let shared = Arc::new(Shared {
            wire: Mutex::default(),
            next_id: AtomicU64::new(1),
            next_stream: AtomicU32::new(1),
            streams: Streams::default(),
            root: Arc::clone(&side),
            facets: Mutex::default(),
            managed: watch::Sender::new(None),
            tap: std::sync::OnceLock::new(),
            retry: Notify::new(),
            stop: CancellationToken::new(),
        });
        let link = Link {
            shared: Arc::downgrade(&shared),
            stop: shared.stop.clone(),
            dial,
            token,
            id: random_hex(8),
            last: None,
            view,
        };
        handle.spawn(link.run());
        Arc::new(Self {
            shared,
            side,
            via: None,
            viewer: None,
            saved: Mutex::default(),
            waker: Mutex::default(),
            woken: Arc::default(),
        })
    }

    /// A machine the host manages, over this connection.
    pub(crate) fn facet(&self, machine_id: &str, place: Arc<Place>) -> Arc<Self> {
        let key = place.key.clone();
        let side = Side::new(Some((machine_id.to_owned(), place)));
        self.shared
            .facets
            .lock()
            .insert(key.clone(), Arc::clone(&side));
        self.shared.facets_follow();
        Arc::new(Self {
            shared: Arc::clone(&self.shared),
            side,
            via: Some(key),
            viewer: None,
            saved: Mutex::default(),
            waker: Mutex::default(),
            woken: Arc::default(),
        })
    }

    /// The same machine, for another of this process's clients.
    pub(crate) fn for_viewer(&self, viewer: u64) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::clone(&self.shared),
            side: Arc::clone(&self.side),
            via: self.via.clone(),
            viewer: Some(viewer),
            saved: Mutex::default(),
            waker: Mutex::default(),
            woken: Arc::default(),
        })
    }

    /// Whether both use one connection.
    pub(crate) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// The machines of the Manager this is connected to.
    pub(crate) fn managed(&self) -> watch::Receiver<Option<Arc<Managed>>> {
        self.shared.managed.subscribe()
    }

    /// Hands on every event of the host itself as it came, from now on.
    pub(crate) fn tap(&self, f: Tap) {
        let _ = self.shared.tap.set(f);
    }

    pub(crate) fn wake_with(&self, waker: Arc<dyn Waker>) {
        *self.waker.lock() = Some(waker);
    }

    /// For a call that sleeping machines wake for, which has its place in the order from now on.
    fn wake(&self, method: &str, args: &Args) -> Option<(Turn, Waking)> {
        if self.shared.wire.lock().out.is_some() && !self.woken.busy() {
            return None;
        }
        let waking = self.waker.lock().as_ref()?.wake(method, args)?;
        Some((self.woken.turn(), waking))
    }

    pub(crate) fn answer_from(&self, saved: Arc<dyn Saved>) {
        *self.saved.lock() = Some(saved);
    }

    pub fn services(self: &Arc<Self>) -> Services {
        Services::new(Arc::clone(self), self.side.events.clone())
    }

    /// The prefix of this machine's ids, when they get one.
    pub fn machine_key(&self) -> Option<&str> {
        let machine = self.side.machine.as_ref();
        machine.map(|(_, place)| place.key.as_str())
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.side.status.subscribe()
    }

    /// Waits until connected, or returns why that will not happen.
    pub async fn connected(&self) -> Result<Welcome> {
        let mut status = self.side.status.subscribe();
        loop {
            {
                let s = status.borrow_and_update();
                match (&s.state, &s.host) {
                    (ConnState::Connected, Some(host)) => return Ok(host.clone()),
                    (ConnState::Refused(e), _) => return Err(Error::new(e.clone())),
                    (ConnState::Closed, _) => return Err(Error::new("the connection is closed")),
                    _ => {}
                }
            }
            if status.changed().await.is_err() {
                return Err(Error::new("the connection is closed"));
            }
        }
    }

    /// Reconnects now instead of at the end of the backoff.
    pub fn retry_now(&self) {
        self.shared.retry.notify_one();
    }

    pub fn close(&self) {
        match &self.via {
            None => self.shared.stop.cancel(),
            Some(key) => {
                let mut facets = self.shared.facets.lock();
                if facets.get(key).is_some_and(|s| Arc::ptr_eq(s, &self.side)) {
                    facets.remove(key);
                }
                drop(facets);
                self.side
                    .status
                    .send_modify(|s| s.state = ConnState::Closed);
            }
        }
    }

    /// Whether this client's window has focus; per connection, like every focus call.
    pub async fn set_app_focused(&self, focused: bool) -> Result<()> {
        let mut args = Args::default();
        args.put("focused", &focused)?;
        Ok(self.call(SET_APP_FOCUSED, &PLAIN, args).await?)
    }

    /// Forgets what the viewer of this handle looks at.
    pub(crate) async fn drop_viewer(&self) {
        let dropped = self.call::<()>(DROP_VIEWER, &PLAIN, Args::default());
        let _ = dropped.await;
    }

    /// Opens a stream to a port of the host, in its own ids. What comes back goes to `sink`.
    pub(crate) fn open_stream(
        &self,
        open: Open,
        sink: Sink,
    ) -> std::result::Result<Stream, String> {
        let out = self.shared.wire.lock().bulk.clone();
        let out = out.ok_or("not connected to the host")?;
        let id = self.shared.next_stream.fetch_add(1, Ordering::Relaxed);
        if !self.shared.streams.add(id, sink) {
            return Err("too many connections at once".into());
        }
        let place = self.via.clone();
        out.push(&Frame::new(id, What::Open(Open { place, ..open })));
        // The connection may have ended meanwhile.
        let now = self.shared.wire.lock().bulk.clone();
        if !now.is_some_and(|now| Arc::ptr_eq(&now, &out)) {
            self.shared.streams.remove(id);
            return Err("the connection was lost".into());
        }
        Ok(Stream { id, out })
    }

    /// When bytes last went to a port of the host over this connection, in Unix ms.
    pub(crate) fn port_bytes_at(&self) -> i64 {
        let bulk = self.shared.wire.lock().bulk.clone();
        bulk.map_or(0, |b| b.bytes_at())
    }

    pub(crate) fn close_stream(&self, id: u32) {
        self.shared.streams.remove(id);
    }

    pub(crate) fn has_stream(&self, id: u32) -> bool {
        self.shared.streams.has(id)
    }

    /// Carries a connection to a port of a workspace there (0 is its own), until it ends. The
    /// error is why it never came about.
    pub(crate) async fn carry(
        &self,
        workspace: &str,
        port: u16,
        tcp: tokio::net::TcpStream,
    ) -> std::result::Result<(), String> {
        let workspace = match &self.side.machine {
            Some((_, place)) => place.own_workspace(workspace).map_err(|e| e.message)?,
            None => workspace.to_owned(),
        };
        let open = Open {
            workspace,
            port,
            place: None,
            agents: None,
        };
        let (stream, inbox, state) = self.begin_stream(open)?;
        ports::carry(tcp, stream.id, &stream.out, inbox).await;
        self.end_stream(stream.id, &state)
    }

    /// Carries `io` to what `agents` names of the sandbox this is connected to, until it ends
    /// or `stop`, which resets it there. The error is why it never came about.
    pub(crate) async fn carry_agents<S>(
        &self,
        agents: ports::Agents,
        io: S,
        stop: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<(), String>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite,
    {
        let open = Open {
            workspace: String::new(),
            port: 0,
            place: None,
            agents: Some(agents),
        };
        let (stream, inbox, state) = self.begin_stream(open)?;
        tokio::select! {
            () = ports::pipe(io, stream.id, &stream.out, inbox) => {}
            () = stop.cancelled() => {
                let reset = What::Reset("it waited unused".into());
                stream.out.push(&ports::Frame::new(stream.id, reset));
            }
        }
        self.end_stream(stream.id, &state)
    }

    /// A stream to carry a connection over, and what will say whether it came about.
    fn begin_stream(
        &self,
        open: Open,
    ) -> std::result::Result<(Stream, ports::Inbox, Opening), String> {
        let (sink, inbox) = ports::sink();
        let state: Opening = Arc::default();
        let seen = Arc::clone(&state);
        let sink = move |what: What| {
            match &what {
                What::Opened => *seen.lock() = Some(Ok(())),
                What::Reset(why) => {
                    seen.lock().get_or_insert_with(|| Err(why.clone()));
                }
                _ => {}
            }
            sink(what)
        };
        let stream = self.open_stream(open, Arc::new(sink))?;
        Ok((stream, inbox, state))
    }

    fn end_stream(&self, id: u32, state: &Opening) -> std::result::Result<(), String> {
        self.close_stream(id);
        let state = state.lock().take();
        state.unwrap_or(Ok(()))
    }

    /// Sends a file's bytes and returns the path the host stored them at.
    pub async fn upload(&self, name: &str, bytes: &[u8]) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Stored {
            path: String,
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, out) = self.begin(id, Utf8Bytes::default(), false, false)?;
        let mut pieces = bytes.chunks(UPLOAD_PIECE).peekable();
        let empty: &[u8] = &[];
        let mut piece = pieces.next().unwrap_or(empty);
        let mut name = name.to_owned();
        loop {
            let last = pieces.peek().is_none();
            let frame = ClientFrame::Upload {
                id,
                name: std::mem::take(&mut name),
                data: STANDARD.encode(piece),
                last,
                place: self.via.clone(),
            };
            if out.send(Message::text(text(&frame))).await.is_err() || last {
                break;
            }
            match pieces.next() {
                Some(p) => piece = p,
                None => break,
            }
        }
        let stored: Stored = self.finish(reply, &Rule::Plain).await?;
        Ok(stored.path)
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        rule: &CallRule,
        mut args: Args,
    ) -> std::result::Result<T, CallError> {
        if let Some((_, place)) = &self.side.machine {
            ids::strip_args(place, rule, &mut args)?;
        }
        let saved = self.saved(method, &args);
        if saved.is_none()
            && let Some((turn, waking)) = self.wake(method, &args)
        {
            if let Some(answer) = waking.await? {
                let body = serde_json::from_str(&answer);
                return self.read(body.unwrap_or_default(), rule.ret);
            }
            turn.come().await;
            let sent = self.send(method, args, self.viewer, false).await;
            drop(turn);
            return self.finish(sent?, rule.ret).await;
        }
        let sent = self.send(method, args, self.viewer, false).await;
        match (sent, saved) {
            (Ok(reply), _) => self.finish(reply, rule.ret).await,
            (Err(e), Some(saved)) if e.code == ErrorCode::Offline => {
                let body = serde_json::from_str(&saved.await?);
                self.read(body.unwrap_or_default(), rule.ret)
            }
            (Err(e), _) => Err(e),
        }
    }

    fn saved(
        &self,
        method: &str,
        args: &Args,
    ) -> Option<futures::future::BoxFuture<'static, std::result::Result<String, CallError>>> {
        // A copy of the arguments only when there will be a use for it.
        if self.shared.wire.lock().out.is_some() {
            return None;
        }
        self.saved.lock().as_ref()?.read(method, args)
    }

    /// Sends a call in the host's own ids and returns once it is on its way, so that calls sent
    /// one after another arrive so.
    async fn send(
        &self,
        method: &str,
        args: Args,
        viewer: Option<u64>,
        raw: bool,
    ) -> std::result::Result<Waiting, CallError> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let frame: Utf8Bytes = text(&ClientFrame::Call {
            id,
            method: method.to_owned(),
            args,
            place: self.via.clone(),
            viewer,
        })
        .into();
        let (reply, out) = self.begin(id, frame.clone(), true, raw)?;
        // A failed send means the connection just went; the call is resent on the next one.
        let _ = out.send(Message::Text(frame)).await;
        Ok(reply)
    }

    /// Passes a call on in the machine's own ids; its reply is `{"ok":…}` or `{"error":…}`.
    pub(crate) async fn relay(
        self: &Arc<Self>,
        method: &str,
        args: Args,
        viewer: Option<u64>,
    ) -> std::result::Result<
        impl Future<Output = std::result::Result<String, CallError>> + Send + use<>,
        CallError,
    > {
        let saved = self.saved(method, &args);
        if saved.is_none()
            && let Some((turn, waking)) = self.wake(method, &args)
        {
            // What comes after it is not held up by this.
            let (me, method) = (Arc::clone(self), method.to_owned());
            let woken = async move {
                if let Some(answer) = waking.await? {
                    return Ok(format!("{{\"ok\":{answer}}}"));
                }
                turn.come().await;
                let sent = me.send(&method, args, viewer, true).await;
                drop(turn);
                answered(Some(sent?)).await
            };
            return Ok(futures::future::Either::Left(woken));
        }
        let sent = self.send(method, args, viewer, true).await;
        let (waiting, saved) = match (sent, saved) {
            (Ok(w), _) => (Some(w), None),
            (Err(e), Some(saved)) if e.code == ErrorCode::Offline => (None, Some(saved)),
            (Err(e), _) => return Err(e),
        };
        Ok(futures::future::Either::Right(async move {
            match saved {
                Some(saved) => Ok(format!("{{\"ok\":{}}}", saved.await?)),
                None => answered(waiting).await,
            }
        }))
    }

    fn begin(
        &self,
        id: u64,
        frame: Utf8Bytes,
        resend: bool,
        raw: bool,
    ) -> std::result::Result<(Waiting, mpsc::Sender<Message>), CallError> {
        let offline = |status: &Status| {
            let why = match &status.state {
                ConnState::Offline(e) | ConnState::Refused(e) => e.clone(),
                _ => "not connected to the host".to_owned(),
            };
            CallError::new(ErrorCode::Offline, why)
        };
        let mut wire = self.shared.wire.lock();
        let Some(out) = wire.out.clone() else {
            return Err(offline(&self.side.status.borrow()));
        };
        let (tx, rx) = oneshot::channel();
        wire.pending.insert(
            id,
            Pending {
                frame,
                parts: String::new(),
                tx,
                resend,
                raw,
            },
        );
        Ok((rx, out))
    }

    async fn finish<T: DeserializeOwned>(
        &self,
        reply: Waiting,
        rule: &Rule,
    ) -> std::result::Result<T, CallError> {
        let answer = reply
            .await
            .unwrap_or_else(|_| Err(CallError::outcome_unknown()))?;
        let body = match answer {
            Answer::Body(b) => b,
            Answer::Text(t) => parse(&t),
        };
        match body.error {
            Some(e) => Err(e),
            None => self.read(body.ok, rule),
        }
    }

    fn read<T: DeserializeOwned>(
        &self,
        mut ok: Value,
        rule: &Rule,
    ) -> std::result::Result<T, CallError> {
        if let Some((_, place)) = &self.side.machine {
            ids::qualify(place, rule, &mut ok);
        }
        serde_json::from_value(ok).map_err(|e| {
            CallError::new(
                ErrorCode::Internal,
                format!("the host's answer could not be read: {e}"),
            )
        })
    }
}

/// `{"ok":…}` or `{"error":…}`, as a relayed call is answered.
async fn answered(waiting: Option<Waiting>) -> std::result::Result<String, CallError> {
    let answer = match waiting {
        Some(w) => w
            .await
            .unwrap_or_else(|_| Err(CallError::outcome_unknown()))?,
        None => return Err(CallError::outcome_unknown()),
    };
    Ok(match answer {
        Answer::Text(t) if t.starts_with('{') => t,
        Answer::Text(_) => {
            let e = "the host's answer could not be read";
            return Err(CallError::new(ErrorCode::Internal, e));
        }
        Answer::Body(b) => match b.error {
            Some(e) => format!("{{\"error\":{}}}", text(&e)),
            None => format!("{{\"ok\":{}}}", b.ok),
        },
    })
}

const PLAIN: CallRule = CallRule {
    args: &[],
    ret: &Rule::Plain,
};

fn parse(whole: &str) -> ReplyBody {
    serde_json::from_str(whole).unwrap_or_else(|e| ReplyBody {
        error: Some(CallError::new(ErrorCode::Internal, e.to_string())),
        ..ReplyBody::default()
    })
}

impl Shared {
    /// Nothing more is sent on the connection, and its streams are over.
    fn unplug(&self) {
        let bulk = {
            let mut wire = self.wire.lock();
            wire.out = None;
            wire.bulk.take()
        };
        if let Some(bulk) = bulk {
            bulk.close();
        }
        self.streams.reset("the connection to the host was lost");
    }

    fn set_state(&self, state: ConnState) {
        self.root.status.send_modify(|s| s.state = state);
        self.facets_follow();
    }

    /// Brings the facets' states up to date with the connection's and the Manager's list.
    fn facets_follow(&self) {
        let Status {
            state,
            resyncs,
            connections,
            host,
        } = self.root.status.borrow().clone();
        let managed = self.managed.borrow().clone();
        for (key, side) in self.facets.lock().iter() {
            let m = managed.iter().flat_map(|m| &m.machines);
            let m = m
                .into_iter()
                .find(|m| recur_domain::machine_key(&m.id).as_ref() == Some(key));
            let next = match (&state, m.map(|m| &m.state)) {
                (ConnState::Connected, Some(MachineState::Connected)) => ConnState::Connected,
                (
                    ConnState::Connected,
                    Some(MachineState::Offline(e) | MachineState::Refused(e)),
                ) => ConnState::Offline(e.clone()),
                (ConnState::Connected, _) => ConnState::Connecting,
                (ConnState::Refused(e), _) => ConnState::Offline(e.clone()),
                (other, _) => other.clone(),
            };
            // Any of both hops counts; the Manager's counters start over with it.
            let epoch = host.as_ref().map_or(0, |h| {
                u64::from_str_radix(h.epoch.get(..12).unwrap_or_default(), 16).unwrap_or(0)
            });
            let count = |a: u64, b: u64| epoch.wrapping_add(a << 24).wrapping_add(b);
            side.status.send_if_modified(|s| {
                let next = Status {
                    state: next,
                    connections: count(connections, m.map_or(0, |m| m.connections)),
                    resyncs: count(resyncs, m.map_or(0, |m| m.resyncs))
                        .wrapping_add(side.missed.load(Ordering::Relaxed)),
                    host: host.clone(),
                };
                let changed = *s != next;
                *s = next;
                changed
            });
        }
    }

    /// Fails calls that were in flight when a connection was lost.
    fn fail_pending(&self, which: impl Fn(&Pending) -> bool) {
        let failed: Vec<Pending> = {
            let mut wire = self.wire.lock();
            let ids: Vec<u64> = wire
                .pending
                .iter()
                .filter(|(_, p)| which(p))
                .map(|(id, _)| *id)
                .collect();
            ids.iter()
                .filter_map(|id| wire.pending.remove(id))
                .collect()
        };
        for p in failed {
            let _ = p.tx.send(Err(CallError::outcome_unknown()));
        }
    }

    fn reply(&self, id: u64, answer: Answer) {
        if let Some(p) = self.wire.lock().pending.remove(&id) {
            let _ = p.tx.send(Ok(answer));
        }
    }
}

/// Why a connection ended.
pub(crate) enum End {
    /// Try again. `served` is whether it got as far as `welcome`.
    Lost {
        why: String,
        served: bool,
    },
    Refused(String),
    Closed,
}

/// The task that keeps the connection: it holds the client weakly, so dropping the last handle
/// ends it.
struct Link {
    shared: Weak<Shared>,
    stop: CancellationToken,
    dial: Dial,
    token: String,
    id: String,
    last: Option<Position>,
    view: View,
}

impl Link {
    async fn run(mut self) {
        let idle = match self.dial {
            Dial::To(_) => None,
            Dial::From(_) => Some("It is not connected."),
            Dial::When(_) => Some(NOT_RUNNING),
        };
        if let Some(why) = idle
            && let Some(shared) = self.shared.upgrade()
        {
            shared.set_state(ConnState::Offline(why.into()));
        }
        let mut backoff = MIN_BACKOFF;
        let mut lost_at = Instant::now();
        let end = loop {
            let (stop, shared) = (self.stop.clone(), self.shared.clone());
            // Where nothing is dialed, nothing else says that it took too long.
            let late = async {
                tokio::time::sleep_until((lost_at + OFFLINE_GRACE).into()).await;
                if let Some(client) = shared.upgrade()
                    && client.root.status.borrow().state != ConnState::Connected
                {
                    client.fail_pending(|_| true);
                }
                std::future::pending().await
            };
            let end = tokio::select! {
                () = stop.cancelled() => End::Closed,
                end = self.serve() => end,
                () = late => End::Closed,
            };
            let Some(client) = self.shared.upgrade() else {
                return;
            };
            client.unplug();
            let (why, served) = match end {
                End::Lost { why, served } => (why, served),
                end => break end,
            };
            if served {
                backoff = MIN_BACKOFF;
                lost_at = Instant::now();
            }
            client.set_state(ConnState::Offline(why));
            // What sleeps does not come back by itself.
            let asleep = || matches!(&self.dial, Dial::When(at) if at.borrow().is_none());
            let sleeps = asleep();
            client.fail_pending(|p| !p.resend || sleeps || lost_at.elapsed() > OFFLINE_GRACE);
            // Nothing is dialed for the machine that dials.
            if sleeps || matches!(self.dial, Dial::From(_)) {
                continue;
            }
            let wait = jitter(backoff);
            backoff = (backoff * 2).min(MAX_BACKOFF);
            tokio::select! {
                () = stop.cancelled() => break End::Closed,
                () = tokio::time::sleep(wait) => {}
                () = client.retry.notified() => {}
                () = woke() => backoff = MIN_BACKOFF,
            }
            if asleep() {
                client.fail_pending(|_| true);
            }
        };
        let Some(client) = self.shared.upgrade() else {
            return;
        };
        client.unplug();
        client.set_state(match end {
            End::Refused(why) => ConnState::Refused(why),
            _ => ConnState::Closed,
        });
        client.fail_pending(|_| true);
    }

    async fn serve(&mut self) -> End {
        let lost = |why: String| End::Lost { why, served: false };
        let mut to = None;
        let (incoming, accepted) = match &mut self.dial {
            Dial::From(i) => (Some(Arc::clone(i)), Some(i.next().await)),
            Dial::To(_) => (None, None),
            Dial::When(at) => {
                match at.wait_for(Option::is_some).await {
                    Ok(t) => to.clone_from(&t),
                    Err(_) => return End::Closed,
                }
                if let Some(shared) = self.shared.upgrade() {
                    shared.set_state(ConnState::Connecting);
                }
                (None, None)
            }
        };
        let gate = match &self.dial {
            Dial::When(at) => Some(at.clone()),
            _ => None,
        };
        let replaced = || async {
            match (&incoming, gate.clone()) {
                (Some(i), _) => i.replaced().await,
                // It sleeps, or is somewhere else now.
                (None, Some(mut at)) => {
                    let _ = at.wait_for(|t| *t != to).await;
                }
                (None, None) => std::future::pending().await,
            }
        };
        let opened = tokio::select! {
            o = tokio::time::timeout(CONNECT_TIMEOUT, self.open(accepted, to.as_ref())) => o,
            () = replaced() => return lost(self.parted("it connected again")),
        };
        let (mut ws, _guard, welcome) = match opened {
            Ok(Ok(o)) => o,
            Ok(Err(end)) => return end,
            Err(_) => return lost(format!("{} did not answer in time", self.dial)),
        };
        let Some(client) = self.shared.upgrade() else {
            return End::Closed;
        };
        if self.view == View::All && welcome.view != Some(View::All) {
            return End::Refused(format!(
                "{} runs Recur {}, {CANNOT_MANAGE}. Update it there.",
                welcome.name, welcome.app
            ));
        }
        if let Some((id, _)) = client
            .root
            .machine
            .as_ref()
            .filter(|(id, _)| *id != welcome.machine)
        {
            return End::Refused(format!(
                "{} is now a different machine ({}, not {id})",
                self.dial, welcome.machine
            ));
        }
        let same_epoch = self.last.as_ref().is_some_and(|l| l.epoch == welcome.epoch);
        // A host that restarted, or forgot this client, cannot say whether a call ran.
        if !(same_epoch && welcome.resumed) {
            client.fail_pending(|_| true);
        }
        if !same_epoch {
            self.last = Some(Position {
                epoch: welcome.epoch.clone(),
                seq: welcome.seq,
            });
        }
        let (tx, mut out) = mpsc::channel(QUEUE);
        let bulk = Arc::new(Queue::default());
        let resend: Vec<Utf8Bytes> = {
            let mut wire = client.wire.lock();
            wire.out = Some(tx);
            wire.bulk = Some(Arc::clone(&bulk));
            for p in wire.pending.values_mut() {
                p.parts.clear();
            }
            wire.pending.values().map(|p| p.frame.clone()).collect()
        };
        client.root.status.send_modify(|s| {
            s.state = ConnState::Connected;
            s.connections += 1;
            s.host = Some(welcome);
        });
        client.facets_follow();
        drop(client);
        let end = |why: String| End::Lost { why, served: true };
        // Whichever side of it is first to see that.
        let lost = |e: tokio_tungstenite::tungstenite::Error| {
            tracing::debug!("remote: {e}");
            "the connection to the host was lost".to_owned()
        };
        for frame in resend {
            if let Err(e) = ws.send(Message::Text(frame)).await {
                return end(lost(e));
            }
        }
        let (mut sink, mut stream) = ws.split();
        let write = async {
            let mut next = async || {
                tokio::select! {
                    biased;
                    m = out.recv() => m,
                    Some(f) = bulk.next() => Some(Message::Binary(f)),
                }
            };
            while let Some(m) = next().await {
                if let Err(e) = sink.send(m).await {
                    return lost(e);
                }
            }
            "the connection closed".to_owned()
        };
        let mut blocks = Blocks::default();
        let parted = self.parted("it is not connected");
        let read = async {
            loop {
                let msg = match tokio::time::timeout(IDLE, stream.next()).await {
                    Err(_) => return end("the host stopped answering".into()),
                    Ok(None) => return end("the host closed the connection".into()),
                    Ok(Some(Err(e))) => return end(lost(e)),
                    Ok(Some(Ok(m))) => m,
                };
                let Some(client) = self.shared.upgrade() else {
                    return End::Closed;
                };
                let t = match msg {
                    Message::Text(t) => t,
                    Message::Binary(b) => {
                        if let Some(f) = Frame::decode(&b) {
                            client.streams.receive(f);
                        }
                        continue;
                    }
                    _ => continue,
                };
                match serde_json::from_str::<HostFrame>(&t) {
                    Ok(HostFrame::Refused {
                        message,
                        retry: false,
                    }) => return End::Refused(message),
                    Ok(HostFrame::Event { seq, name, .. }) if t.len() > MAX_EVENT => {
                        tracing::warn!("remote: {name} of {} bytes is dropped", t.len());
                        let seq = seq.unwrap_or_default();
                        let missed = HostFrame::Resync { seq, place: None };
                        receive(&client, &mut self.last, &mut blocks, missed);
                    }
                    Ok(frame) => receive(&client, &mut self.last, &mut blocks, frame),
                    Err(e) => tracing::debug!("remote: unreadable frame: {e}"),
                }
            }
        };
        tokio::select! {
            why = write => end(why),
            e = read => e,
            () = replaced() => end(parted),
            () = woke() => end("this machine was asleep".into()),
        }
    }

    /// Why a connection that was not lost is over.
    fn parted(&self, why: &str) -> String {
        match self.dial {
            Dial::When(_) => NOT_RUNNING.to_owned(),
            _ => why.to_owned(),
        }
    }

    async fn open(
        &self,
        accepted: Option<Accepted>,
        to: Option<&(Target, String)>,
    ) -> std::result::Result<(Ws, Option<tokio_util::sync::DropGuard>, Welcome), End> {
        let lost = |why: String| End::Lost { why, served: false };
        let target = match (&self.dial, to) {
            (Dial::To(target), _) => Some((target, &self.token)),
            (_, to) => to.map(|(target, token)| (target, token)),
        };
        let (mut ws, guard, token) = match (target, accepted) {
            (Some((target, token)), _) => {
                let (mut ws, guard) = websocket(target, "/ws").await.map_err(lost)?;
                let token = prove(&mut ws, token, &self.dial).await?;
                (ws, guard, token)
            }
            // Who dials has shown who it is, and was shown who answers.
            (None, Some((ws, over))) => (ws, Some(over), String::new()),
            (None, None) => return Err(lost("it is not connected".into())),
        };
        let hello = ClientFrame::Hello {
            protocol: PROTOCOL,
            app: APP_VERSION.to_owned(),
            token,
            client: self.id.clone(),
            last: self.last.clone(),
            view: self.view,
            runner: None,
        };
        ws.send(Message::text(text(&hello)))
            .await
            .map_err(|e| lost(e.to_string()))?;
        match answer(&mut ws).await? {
            HostFrame::Welcome(w) => Ok((ws, guard, w)),
            _ => Err(lost(UNREADABLE.into())),
        }
    }
}

/// Has the host show that it knows this device, and returns the token sealed for this
/// connection.
pub(crate) async fn prove(ws: &mut Ws, token: &str, to: &Dial) -> std::result::Result<String, End> {
    let lost = |why: String| End::Lost { why, served: false };
    let hash = hash(token);
    let nonce = random_hex(16);
    let prove = ClientFrame::Prove {
        key: key_id(&hash),
        nonce: nonce.clone(),
    };
    ws.send(Message::text(text(&prove)))
        .await
        .map_err(|e| lost(e.to_string()))?;
    match answer(ws).await? {
        HostFrame::Proof {
            proof: p,
            nonce: theirs,
        } if same(&p, &proof(&hash, &nonce, &theirs)) => Ok(seal(token, &nonce, &theirs)),
        _ => Err(lost(format!(
            "what answers at {to} is not the host this device is paired with"
        ))),
    }
}

/// Returns after this machine slept: its sockets are likely dead, and their silence would take a
/// minute to notice. The clock on the wall goes on while a machine sleeps and the monotonic one
/// does not.
pub(crate) async fn woke() {
    const TICK: Duration = Duration::from_secs(5);
    const SLEPT: Duration = Duration::from_secs(20);
    loop {
        let wall = std::time::SystemTime::now();
        tokio::time::sleep(TICK).await;
        if wall.elapsed().is_ok_and(|e| e > TICK + SLEPT) {
            return;
        }
    }
}

/// Of a sandbox.
const NOT_RUNNING: &str = "It is not running.";

const UNREADABLE: &str = "the host's answer could not be read";

/// The next frame while connecting, or the refusal it is.
pub(crate) async fn answer(ws: &mut Ws) -> std::result::Result<HostFrame, End> {
    let lost = |why: String| End::Lost { why, served: false };
    loop {
        let Some(Ok(msg)) = ws.next().await else {
            return Err(lost("the host closed the connection".into()));
        };
        let Message::Text(t) = msg else { continue };
        return match serde_json::from_str(&t) {
            Ok(HostFrame::Refused {
                message,
                retry: false,
            }) => Err(End::Refused(message)),
            Ok(HostFrame::Refused { message, .. }) => Err(lost(message)),
            Ok(frame) => Ok(frame),
            Err(_) => Err(lost(UNREADABLE.into())),
        };
    }
}

fn receive(client: &Shared, last: &mut Option<Position>, blocks: &mut Blocks, frame: HostFrame) {
    let mut reached = |seq: u64| {
        if let Some(l) = last {
            l.seq = l.seq.max(seq);
        }
    };
    match frame {
        HostFrame::Event {
            seq,
            name,
            mut data,
            more,
            place,
            viewer,
        } => {
            let side = match &place {
                None => Some(Arc::clone(&client.root)),
                Some(key) => client.facets.lock().get(key).cloned(),
            };
            if let Some(side) = side
                && blocks.complete(place.as_deref().unwrap_or_default(), &name, &mut data, more)
            {
                if place.is_none()
                    && let Some(tap) = client.tap.get()
                {
                    tap(&name, &data, viewer);
                }
                side.event(&name, data, viewer);
            }
            if let Some(seq) = seq {
                reached(seq);
            }
        }
        HostFrame::Managed(m) => {
            client.managed.send_replace(Some(Arc::new(m)));
            client.facets_follow();
        }
        HostFrame::Reply { id, body } => client.reply(id, Answer::Body(body)),
        HostFrame::Part { id, data, last } => {
            let whole = {
                let mut wire = client.wire.lock();
                let Some(p) = wire.pending.get_mut(&id) else {
                    return;
                };
                if p.parts.len() + data.len() > MAX_REPLY {
                    let p = wire.pending.remove(&id);
                    let e = CallError::new(ErrorCode::Internal, "the host's answer is too large");
                    if let Some(p) = p {
                        let _ = p.tx.send(Err(e));
                    }
                    return;
                }
                p.parts.push_str(&data);
                last.then(|| (std::mem::take(&mut p.parts), p.raw))
            };
            if let Some((whole, raw)) = whole {
                let answer = match raw {
                    true => Answer::Text(whole),
                    false => Answer::Body(parse(&whole)),
                };
                client.reply(id, answer);
            }
        }
        HostFrame::Resync { seq, place } => {
            reached(seq);
            match place {
                None => client.root.status.send_modify(|s| s.resyncs += 1),
                Some(key) => {
                    if let Some(side) = client.facets.lock().get(&key) {
                        side.missed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            client.facets_follow();
        }
        HostFrame::Tick { seq } => reached(seq),
        HostFrame::Proof { .. } | HostFrame::Welcome(_) | HostFrame::Refused { .. } => {}
    }
}

/// `d` plus up to a quarter, so clients do not all come back at once.
pub(crate) fn jitter(d: Duration) -> Duration {
    let r = RandomState::new().build_hasher().finish() % 256;
    d + d * u32::try_from(r).unwrap_or(0) / 1024
}

include!(concat!(env!("OUT_DIR"), "/client.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    /// Pieces are passed on unread, and become part of a frame.
    #[tokio::test]
    async fn a_reply_in_pieces_that_is_none_is_not_passed_on() {
        let handle = tokio::runtime::Handle::current();
        let target = Target::parse("ws://127.0.0.1:1").unwrap();
        let client = RemoteClient::connect(&handle, target, "t".into());
        let (tx, _out) = mpsc::channel(8);
        client.shared.wire.lock().out = Some(tx);
        for (id, data, ok) in [
            (1, "", false),
            (2, "\u{fc}", false),
            (3, "{\"ok\":1}", true),
        ] {
            let reply = client.relay("x.y", Args::default(), None).await.unwrap();
            let part = HostFrame::Part {
                id,
                data: data.into(),
                last: true,
            };
            receive(&client.shared, &mut None, &mut Blocks::default(), part);
            assert_eq!(reply.await.is_ok(), ok, "{data:?}");
        }
    }

    #[tokio::test]
    async fn an_endless_reply_fails_its_call() {
        let handle = tokio::runtime::Handle::current();
        let target = Target::parse("ws://127.0.0.1:1").unwrap();
        let client = RemoteClient::connect(&handle, target, "t".into());
        let (tx, _out) = mpsc::channel(1);
        client.shared.wire.lock().out = Some(tx);
        let (mut reply, _) = client.begin(1, Utf8Bytes::default(), true, false).unwrap();
        for _ in 0..8 {
            let data = "x".repeat(MAX_REPLY / 4);
            let part = HostFrame::Part {
                id: 1,
                data,
                last: false,
            };
            receive(&client.shared, &mut None, &mut Blocks::default(), part);
        }
        assert!(reply.try_recv().unwrap().is_err());
        assert!(client.shared.wire.lock().pending.is_empty());
    }
}
