//! Reconnects, replay, retries, and what a connection owns.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use recur_remote::{ClientHooks, ConnState, DeviceKind, Limits, MAY_HAVE_RUN};
use recur_services::app::ClientId;
use recur_services::fake::{Fake, Overrides, hold};
use recur_services::{AppEvent, Result, Services};
use recur_term::Event as TermEvent;
use serde_json::{Value, json};

use crate::support::{Host, Raw, until};

fn fake() -> Services {
    Fake::fresh(Overrides::default()).services()
}

fn notice(text: &str) -> AppEvent {
    AppEvent::SessionNotice(recur_services::events::SessionText {
        text: text.into(),
        ..Default::default()
    })
}

async fn welcomed(host: &Host, token: &str, client: &str, last: Value) -> (Raw, Value) {
    let mut raw = host.raw().await;
    let w = raw.hello(token, client, last).await;
    assert_eq!(w["type"], "welcome", "{w}");
    (raw, w)
}

#[tokio::test]
async fn a_reconnect_replays_what_it_missed() {
    let host = Host::start(fake()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (mut raw, w) = welcomed(&host, &token, "c", Value::Null).await;
    assert_eq!(w["resumed"], false);
    host.services.emit(notice("one"));
    let first = raw.expect("event").await;
    drop(raw);
    host.services.emit(notice("two"));
    host.services.emit(notice("three"));
    let last = json!({ "epoch": w["epoch"], "seq": first["seq"] });
    let (mut raw, w) = welcomed(&host, &token, "c", last).await;
    assert_eq!(w["resumed"], true);
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "two");
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "three");
    host.services.emit(notice("four"));
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "four");
}

/// A streamed block is sent whole once, then what was added; a replay has the latest whole.
#[tokio::test]
async fn a_streamed_block_costs_its_length() {
    let host = Host::start(fake()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let delta = |text: &str, seq: i64, done: bool| {
        AppEvent::SessionDelta(recur_services::events::SessionDelta {
            text: text.into(),
            seq: Some(seq),
            replace: true,
            done,
            ..Default::default()
        })
    };
    let client = host.client(DeviceKind::Desktop).await;
    let mut events = client.services().subscribe();
    let (mut raw, w) = welcomed(&host, &token, "c", Value::Null).await;
    host.services.emit(delta("One", 1, false));
    let first = raw.next().await.unwrap();
    assert_eq!(
        (&first["data"]["text"], &first["more"]),
        (&json!("One"), &Value::Null)
    );
    let (mut late, _) = welcomed(&host, &token, "late", Value::Null).await;
    host.services.emit(delta("One two", 2, false));
    let f = raw.next().await.unwrap();
    assert_eq!(
        (&f["data"]["text"], &f["more"]),
        (&json!(" two"), &json!(true))
    );
    assert_eq!(late.next().await.unwrap()["data"]["text"], "One two");
    drop(raw);
    host.services.emit(delta("One two three", 3, false));
    host.services.emit(delta("One two three four", 4, false));
    assert_eq!(late.next().await.unwrap()["data"]["text"], " three");

    let last = json!({ "epoch": w["epoch"], "seq": first["seq"] });
    let (mut raw, _) = welcomed(&host, &token, "c", last).await;
    assert_eq!(
        raw.next().await.unwrap()["data"]["text"],
        "One two three four"
    );
    // Another text under the same names is another block.
    host.services.emit(delta("Other", 5, false));
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "Other");
    host.services.emit(delta("Other.", 6, true));
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "Other.");

    let mut whole = Vec::new();
    while whole.len() < 6 {
        if let AppEvent::SessionDelta(d) = events.recv().await.unwrap() {
            whole.push(d.text);
        }
    }
    let want = [
        "One",
        "One two",
        "One two three",
        "One two three four",
        "Other",
        "Other.",
    ];
    assert_eq!(whole, want);
}

#[tokio::test]
async fn outside_the_ring_or_in_a_new_epoch_it_resyncs() {
    let limits = Limits {
        ring_bytes: 2000,
        ..Limits::default()
    };
    let mut host = Host::with(fake(), limits, None).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (raw, w) = welcomed(&host, &token, "c", Value::Null).await;
    drop(raw);
    for i in 0..50 {
        host.services.emit(notice(&format!("event {i}")));
    }
    let last = json!({ "epoch": w["epoch"], "seq": 0 });
    let mut raw = loop {
        let (raw, w) = welcomed(&host, &token, "c", last.clone()).await;
        if w["seq"] == 50 {
            break raw;
        }
    };
    let f = raw.next().await.unwrap();
    assert_eq!((&f["type"], &f["seq"]), (&json!("resync"), &json!(50)));
    let inside = json!({ "epoch": w["epoch"], "seq": 48 });
    let (mut raw, _) = welcomed(&host, &token, "c", inside).await;
    assert_eq!(raw.next().await.unwrap()["data"]["text"], "event 48");
    host.stop().await;
    host.serve().await;
    let (mut raw, again) = welcomed(&host, &token, "c", last).await;
    assert_ne!(again["epoch"], w["epoch"]);
    assert_eq!(
        again["machine"], w["machine"],
        "the machine id is permanent"
    );
    assert_eq!(raw.next().await.unwrap()["type"], "resync");
}

#[tokio::test]
async fn a_slow_client_is_closed_and_then_resyncs() {
    let limits = Limits {
        ring_bytes: 64 << 10,
        outbox_bytes: 256 << 10,
        ..Limits::default()
    };
    let host = Host::with(fake(), limits, None).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (raw, w) = welcomed(&host, &token, "slow", Value::Null).await;
    let (mut quick, _) = welcomed(&host, &token, "quick", Value::Null).await;
    let reader = tokio::spawn(async move {
        let mut n = 0;
        while n < 200 {
            quick.expect("event").await;
            n += 1;
        }
    });
    let text = "x".repeat(100 << 10);
    for _ in 0..200 {
        host.services.emit(notice(&text));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    reader.await.unwrap();
    until("the slow client is gone", || {
        host.server.as_ref().unwrap().connections() <= 1
    })
    .await;
    drop(raw);
    let last = json!({ "epoch": w["epoch"], "seq": 0 });
    let (mut raw, _) = welcomed(&host, &token, "slow", last).await;
    assert_eq!(raw.next().await.unwrap()["type"], "resync");
}

#[tokio::test]
async fn a_call_sent_again_runs_once() {
    let runs = Arc::new(AtomicU32::new(0));
    let (answer, release) = hold();
    let slot = Mutex::new(Some(answer));
    let count = Arc::clone(&runs);
    let overrides = Overrides::default().message_workspace(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        slot.lock()
            .take()
            .unwrap_or_else(|| Ok("again".to_owned()).into())
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let call = json!({
        "type": "call", "id": 7, "method": "briefing.message_workspace",
        "args": { "workspace_id": "w", "message": "hi" },
    });
    let (mut raw, _) = welcomed(&host, &token, "c", Value::Null).await;
    raw.send(call.clone()).await;
    until("running", || runs.load(Ordering::SeqCst) == 1).await;
    drop(raw);
    // The call outlives its connection, and its result goes to the new one.
    let (mut raw, _) = welcomed(&host, &token, "c", Value::Null).await;
    raw.send(call.clone()).await;
    release.send(Ok("sent".to_owned()));
    assert_eq!(raw.expect("reply").await["ok"], "sent");
    drop(raw);
    let (mut raw, _) = welcomed(&host, &token, "c", Value::Null).await;
    raw.send(call.clone()).await;
    let f = raw.expect("reply").await;
    assert_eq!((&f["id"], &f["ok"]), (&json!(7), &json!("sent")));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // The same id from another client is another call.
    let (mut other, _) = welcomed(&host, &token, "c2", Value::Null).await;
    other.send(call).await;
    assert_eq!(other.expect("reply").await["ok"], "again");
}

#[tokio::test]
async fn the_client_retries_in_flight_calls_by_id() {
    let runs = Arc::new(AtomicU32::new(0));
    let (answer, release) = hold();
    let slot = Mutex::new(Some(answer));
    let count = Arc::clone(&runs);
    let overrides = Overrides::default().message_workspace(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        slot.lock().take().expect("runs once")
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let proxy = Proxy::to(host.addr).await;
    let client = proxy.client(&host).await;
    let services = client.services();
    let pending = tokio::spawn(async move { services.briefing.message_workspace("w", "hi").await });
    until("running", || runs.load(Ordering::SeqCst) == 1).await;
    proxy.cut();
    until("reconnected", || client.status().borrow().connections == 2).await;
    release.send(Ok("sent".to_owned()));
    assert_eq!(pending.await.unwrap().unwrap(), "sent");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(client.status().borrow().resyncs, 0);
}

#[tokio::test]
async fn a_restarted_host_leaves_the_outcome_unknown() {
    let runs = Arc::new(AtomicU32::new(0));
    let (answer, _release) = hold();
    let slot = Mutex::new(Some(answer));
    let count = Arc::clone(&runs);
    let overrides = Overrides::default().message_workspace(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        slot.lock().take().expect("never retried")
    });
    let mut host = Host::start(Fake::fresh(overrides).services()).await;
    let client = host.client(DeviceKind::Desktop).await;
    let services = client.services();
    let pending = tokio::spawn(async move { services.briefing.message_workspace("w", "hi").await });
    until("running", || runs.load(Ordering::SeqCst) == 1).await;
    host.stop().await;
    until("offline", || {
        matches!(client.status().borrow().state, ConnState::Offline(_))
    })
    .await;
    let e = client.services().inbox.get_inbox().await.unwrap_err();
    assert_ne!(e.message, MAY_HAVE_RUN, "a call made offline did not run");
    host.serve().await;
    client.retry_now();
    assert_eq!(pending.await.unwrap().unwrap_err().message, MAY_HAVE_RUN);
    until("resynced", || client.status().borrow().resyncs == 1).await;
    client.services().inbox.get_inbox().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn events_resume_across_a_lost_connection() {
    let host = Host::start(fake()).await;
    let proxy = Proxy::to(host.addr).await;
    let client = proxy.client(&host).await;
    let mut events = client.services().subscribe();
    host.services.emit(notice("one"));
    assert_eq!(events.recv().await, Some(notice("one")));
    proxy.cut();
    for i in 0..20 {
        host.services.emit(notice(&format!("e{i}")));
    }
    for i in 0..20 {
        assert_eq!(events.recv().await, Some(notice(&format!("e{i}"))));
    }
    assert_eq!(client.status().borrow().resyncs, 0);
}

#[tokio::test]
async fn terminal_writes_keep_their_order() {
    let got = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&got);
    let first = AtomicU32::new(0);
    let overrides = Overrides::default().write_terminal(move |_, (_, data)| {
        let sink = Arc::clone(&sink);
        let slow = first.fetch_add(1, Ordering::SeqCst) == 0;
        recur_services::fake::Answer::later(async move {
            if slow {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            sink.lock().push_str(&data);
            Ok(())
        })
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (mut raw, _) = welcomed(&host, &token, "c", Value::Null).await;
    for (i, c) in "abcdefgh".chars().enumerate() {
        raw.send(json!({
            "type": "call", "id": i + 1, "method": "terminal.write_terminal",
            "args": { "id": "t", "data": c.to_string() },
        }))
        .await;
    }
    until("all written", || got.lock().len() == 8).await;
    assert_eq!(*got.lock(), "abcdefgh");
}

/// Records what each client did.
#[derive(Default)]
struct Hooks {
    calls: Mutex<Vec<String>>,
    clients: Mutex<Vec<ClientId>>,
}

impl Hooks {
    /// The calls, with the order the client connected in place of its id.
    fn log(&self, client: ClientId, what: String) -> Result<()> {
        let clients = self.clients.lock();
        let conn = clients.iter().position(|c| *c == client).unwrap() + 1;
        self.calls.lock().push(format!("{conn} {what}"));
        Ok(())
    }
}

#[async_trait]
impl ClientHooks for Hooks {
    fn connect(&self) -> ClientId {
        let id = ClientId::mint();
        self.clients.lock().push(id);
        id
    }
    async fn set_app_focused(&self, c: ClientId, focused: bool) -> Result<()> {
        self.log(c, format!("focused {focused}"))
    }
    async fn set_chat_focus(&self, c: ClientId, ws: &str, code: &str) -> Result<()> {
        self.log(c, format!("chat {ws} {code}"))
    }
    async fn set_app_chat_focus(&self, c: ClientId, visible: bool, code: &str) -> Result<()> {
        self.log(c, format!("app chat {visible} {code}"))
    }
    async fn set_chat_ui_occluded(&self, c: ClientId, occluded: bool) -> Result<()> {
        self.log(c, format!("occluded {occluded}"))
    }
    async fn watch_workspace(&self, c: ClientId, ws: &str) -> Result<()> {
        self.log(c, format!("watch {ws}"))
    }
    async fn unwatch_workspace(&self, c: ClientId, ws: &str) -> Result<()> {
        self.log(c, format!("unwatch {ws}"))
    }
    async fn attach_terminal(&self, c: ClientId, id: &str) -> Result<String> {
        self.log(c, format!("attach {id}"))?;
        Ok("cmVwbGF5".into())
    }
    async fn detach_terminal(&self, c: ClientId, id: &str) -> Result<()> {
        self.log(c, format!("detach {id}"))
    }
    async fn ack_terminal(&self, c: ClientId, id: &str, n: i64) -> Result<()> {
        self.log(c, format!("ack {id} {n}"))
    }
    async fn drop_client(&self, c: ClientId) {
        let _ = self.log(c, "drop".into());
    }
}

#[tokio::test]
async fn focus_watches_and_attachments_belong_to_the_connection() {
    let hooks = Arc::new(Hooks::default());
    let host = Host::with(fake(), Limits::default(), Some(hooks.clone())).await;
    let client = host.client(DeviceKind::Desktop).await;
    let s = client.services();
    client.set_app_focused(true).await.unwrap();
    s.workspaces
        .set_workspace_chat_focus("w", "A")
        .await
        .unwrap();
    s.workspaces.set_chat_ui_occluded(true).await.unwrap();
    s.briefing.set_app_chat_focus(true, "APP").await.unwrap();
    s.workspaces.watch_workspace("w").await.unwrap();
    s.workspaces.unwatch_workspace("w").await.unwrap();
    assert_eq!(s.terminal.attach_terminal("t").await.unwrap(), "cmVwbGF5");
    s.terminal.ack_terminal("t", 5).await.unwrap();
    client.close();
    until("dropped", || {
        hooks.calls.lock().last().is_some_and(|l| l == "1 drop")
    })
    .await;
    assert_eq!(
        *hooks.calls.lock(),
        [
            "1 focused true",
            "1 chat w A",
            "1 occluded true",
            "1 app chat true APP",
            "1 watch w",
            "1 unwatch w",
            "1 attach t",
            "1 ack t 5",
            "1 detach t",
            "1 drop",
        ]
    );
}

#[tokio::test]
async fn terminal_output_goes_to_the_attached_client_after_its_replay() {
    let hooks = Arc::new(Hooks::default());
    let host = Host::with(fake(), Limits::default(), Some(hooks.clone())).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (mut viewer, _) = welcomed(&host, &token, "viewer", Value::Null).await;
    let (mut other, _) = welcomed(&host, &token, "other", Value::Null).await;
    let client = hooks.clients.lock()[0];
    let data = |s: &str| {
        AppEvent::Term(TermEvent::Data {
            id: "t".into(),
            viewer: client.viewer(),
            answer: true,
            data: s.into(),
        })
    };
    host.services.emit(data("before"));
    let f = viewer
        .call(1, "terminal.attach_terminal", json!({ "id": "t" }))
        .await;
    assert_eq!(f["ok"], "cmVwbGF5");
    host.services.emit(data("hi"));
    let f = viewer.next().await.unwrap();
    assert_eq!(
        (&f["name"], &f["data"]["data"]),
        (&json!("term.data"), &json!("aGk="))
    );
    assert!(f["seq"].is_null(), "not replayed");
    host.services.emit(AppEvent::Term(TermEvent::Detached {
        id: "t".into(),
        viewer: client.viewer(),
    }));
    assert_eq!(viewer.next().await.unwrap()["name"], "term.detached");
    host.services.emit(data("dropped"));
    viewer
        .call(2, "terminal.attach_terminal", json!({ "id": "t" }))
        .await;
    viewer
        .call(3, "terminal.detach_terminal", json!({ "id": "t" }))
        .await;
    host.services.emit(data("after"));
    host.services.emit(notice("end"));
    assert_eq!(viewer.next().await.unwrap()["data"]["text"], "end");
    assert_eq!(other.next().await.unwrap()["data"]["text"], "end");
}

#[tokio::test]
async fn lsp_frames_go_only_to_the_client_that_opened_the_session() {
    use recur_services::api::{EnsureResult, SessionInfo};
    use recur_services::events::LspMessage;
    let overrides = Overrides::default().ensure_lsp(|_, _| {
        Ok(EnsureResult {
            session: SessionInfo {
                id: "lsp-1".into(),
                available: true,
                ..Default::default()
            },
            ..Default::default()
        })
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let (mut opener, w) = welcomed(&host, &token, "opener", Value::Null).await;
    let (mut other, _) = welcomed(&host, &token, "other", Value::Null).await;
    let args = json!({ "project_id": "p", "workspace_id": "w", "language_id": "rust", "rel_path": "a.rs" });
    opener.call(1, "lsp.ensure_lsp", args).await;
    let msg = |id: &str| {
        AppEvent::LspMessage(LspMessage {
            id: id.into(),
            message: "{}".into(),
        })
    };
    host.services.emit(msg("local"));
    host.services.emit(msg("lsp-1"));
    host.services.emit(notice("end"));
    let f = opener.next().await.unwrap();
    assert_eq!(
        (&f["name"], &f["data"]["id"]),
        (&json!("lsp.message"), &json!("lsp-1"))
    );
    assert_eq!(other.next().await.unwrap()["data"]["text"], "end");
    // Replayed to the same client only.
    drop((opener, other));
    let last = json!({ "epoch": w["epoch"], "seq": 0 });
    let (mut opener, _) = welcomed(&host, &token, "opener", last.clone()).await;
    assert_eq!(opener.next().await.unwrap()["name"], "lsp.message");
    let (mut other, _) = welcomed(&host, &token, "other", last).await;
    assert_eq!(other.next().await.unwrap()["data"]["text"], "end");
}

/// A TCP proxy whose connections can be cut while the host keeps running.
struct Proxy {
    addr: std::net::SocketAddr,
    cut: tokio::sync::broadcast::Sender<()>,
}

impl Proxy {
    async fn to(host: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cut, _) = tokio::sync::broadcast::channel(1);
        let tx = cut.clone();
        tokio::spawn(async move {
            while let Ok((mut a, _)) = listener.accept().await {
                let mut cut = tx.subscribe();
                tokio::spawn(async move {
                    let mut b = tokio::net::TcpStream::connect(host).await.unwrap();
                    tokio::select! {
                        _ = cut.recv() => {}
                        _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                    }
                });
            }
        });
        Self { addr, cut }
    }

    fn cut(&self) {
        let _ = self.cut.send(());
    }

    async fn client(&self, host: &Host) -> Arc<recur_remote::RemoteClient> {
        let client = recur_remote::RemoteClient::connect(
            &tokio::runtime::Handle::current(),
            recur_remote::Target::parse(&format!("ws://{}", self.addr)).unwrap(),
            host.token(DeviceKind::Desktop).await,
        );
        client.connected().await.unwrap();
        client
    }
}
