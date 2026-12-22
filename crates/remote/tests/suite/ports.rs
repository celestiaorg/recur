//! Ports of other machines' workspaces at localhost here, straight and through a Manager.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt as _, StreamExt as _};
use recur_domain::Workspace;
use recur_remote::{DeviceKind, PROTOCOL, proof};
use recur_services::Services;
use recur_services::api::WorkspacePort;
use recur_services::fake::Fake;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use crate::manager::{Setup, machine, project, workspace};
use crate::router::{Client, add, until_async};
use crate::support::{Host, PATIENCE, Raw, until};

const W: &str = "app.toasty-bagel_k7mq2xf9";
const V: &str = "app.zesty-ramen_abcdefgh";
const MB: usize = 1 << 20;

fn set(fake: &Fake, workspace: &str, ports: &[(u16, bool)]) {
    let ports = ports.iter().map(|(port, own)| WorkspacePort {
        port: *port,
        own: *own,
        listening: true,
        ..WorkspacePort::default()
    });
    fake.with_seed(|s| s.ports.insert(workspace.into(), ports.collect()));
}

/// A server on a port of its own: the first line says what it is to do.
async fn server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            tokio::spawn(serve(tcp));
        }
    });
    port
}

fn pattern(at: usize, n: usize) -> Vec<u8> {
    (at..at + n).map(|i| (i % 251) as u8).collect()
}

async fn line(tcp: &mut TcpStream) -> String {
    let mut out = Vec::new();
    while let Ok(b) = tcp.read_u8().await {
        if b == b'\n' {
            break;
        }
        out.push(b);
    }
    String::from_utf8(out).unwrap()
}

async fn serve(mut tcp: TcpStream) {
    match line(&mut tcp).await.as_str() {
        "echo" => {
            let (mut r, mut w) = tcp.split();
            let _ = tokio::io::copy(&mut r, &mut w).await;
        }
        // Answers only once the other side said all it has.
        "after" => {
            let mut all = Vec::new();
            let _ = tcp.read_to_end(&mut all).await;
            let _ = tcp
                .write_all(format!("{} bytes", all.len()).as_bytes())
                .await;
        }
        "down" => {
            for at in (0..100 * MB).step_by(MB) {
                if tcp.write_all(&pattern(at, MB)).await.is_err() {
                    return;
                }
            }
        }
        "up" => {
            let (mut at, mut buf) = (0, vec![0; 64 << 10]);
            loop {
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                assert_eq!(buf[..n], pattern(at, n)[..], "at {at}");
                at += n;
            }
            let _ = tcp.write_all(format!("{at}").as_bytes()).await;
        }
        "deaf" => {
            let _hold = tcp;
            std::future::pending::<()>().await;
        }
        "events" => {
            for i in 0..5 {
                let _ = tcp.write_all(format!("data: {i}\n\n").as_bytes()).await;
                let _ = tcp.read_u8().await;
            }
        }
        "reset" => {
            let _ = tcp.set_zero_linger();
        }
        _ => {}
    }
}

async fn at(local: u16, what: &str) -> TcpStream {
    reached(local, what).await.unwrap()
}

/// One that is refused may be reset before it is seen to be there.
async fn reached(local: u16, what: &str) -> std::io::Result<TcpStream> {
    let mut tcp = TcpStream::connect(("127.0.0.1", local)).await?;
    let _ = tcp.write_all(format!("{what}\n").as_bytes()).await;
    Ok(tcp)
}

async fn echoes(local: u16, text: &str) -> bool {
    let Ok(mut tcp) = reached(local, "echo").await else {
        return false;
    };
    let _ = tcp.write_all(text.as_bytes()).await;
    let mut got = vec![0; text.len()];
    let read = tokio::time::timeout(PATIENCE, tcp.read_exact(&mut got)).await;
    matches!(read, Ok(Ok(_))) && got == text.as_bytes()
}

/// Everything a program here may do with a port there.
async fn works(local: u16, how: &str) {
    assert!(echoes(local, "hello").await, "{how}");
    // `localhost` may be either.
    assert!(TcpStream::connect(("::1", local)).await.is_ok(), "{how}");

    let mut tcp = at(local, "after").await;
    tcp.write_all(&[1; 70_000]).await.unwrap();
    tcp.shutdown().await.unwrap();
    let mut said = String::new();
    tcp.read_to_string(&mut said).await.unwrap();
    assert_eq!(said, "70000 bytes", "{how}: half closed");

    let t = Instant::now();
    let mut tcp = at(local, "down").await;
    let (mut seen, mut buf) = (0, vec![0; 256 << 10]);
    loop {
        let n = tcp.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        assert_eq!(buf[..n], pattern(seen, n)[..], "{how}: at {seen}");
        seen += n;
    }
    assert_eq!(seen, 100 * MB, "{how}");
    let down = t.elapsed();

    let t = Instant::now();
    let tcp = at(local, "up").await;
    let (mut r, mut w) = tcp.into_split();
    let mut said = String::new();
    let sending = async {
        for at in (0..100 * MB).step_by(MB) {
            w.write_all(&pattern(at, MB)).await.unwrap();
        }
        w.shutdown().await.unwrap();
    };
    let (_, read) = tokio::join!(sending, r.read_to_string(&mut said));
    read.unwrap();
    assert_eq!(said, (100 * MB).to_string(), "{how}");
    println!("TIME {how}: 100 MB down {down:?}, up {:?}", t.elapsed());

    // Each event as it comes, and not all at the end.
    let mut tcp = at(local, "events").await;
    for i in 0..5 {
        let mut event = [0; 9];
        let read = tokio::time::timeout(PATIENCE, tcp.read_exact(&mut event)).await;
        read.expect(how).unwrap();
        assert_eq!(event, *format!("data: {i}\n\n").as_bytes(), "{how}");
        tcp.write_all(b".").await.unwrap();
    }

    let mut tcp = at(local, "reset").await;
    let read = tokio::time::timeout(PATIENCE, tcp.read_u8()).await;
    let kind = read.unwrap().unwrap_err().kind();
    assert_eq!(kind, std::io::ErrorKind::ConnectionReset, "{how}");
}

async fn many(local: u16, how: &str) {
    let t = Instant::now();
    let all = futures::future::join_all((0..200).map(|i| async move {
        let mut tcp = at(local, "echo").await;
        let text = format!("number {i}");
        tcp.write_all(text.as_bytes()).await.unwrap();
        let mut got = vec![0; text.len()];
        let read = tokio::time::timeout(PATIENCE, tcp.read_exact(&mut got)).await;
        // All are open at once until the last answered.
        (read.is_ok_and(|r| r.is_ok()) && got == text.as_bytes(), tcp)
    }))
    .await;
    assert!(all.iter().all(|(ok, _)| *ok), "{how}");
    println!("TIME {how}: 200 connections at once {:?}", t.elapsed());
}

/// A server that does not read holds up its own connection and no other.
async fn deaf(local: u16, how: &str) {
    let mut stuck = at(local, "deaf").await;
    let mut sent = 0;
    let chunk = vec![0; 64 << 10];
    while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(1), stuck.write(&chunk)).await {
        sent += n;
        assert!(sent < 64 * MB, "{how}: somebody keeps it all");
    }
    assert!(echoes(local, "others go on").await, "{how}");
}

struct Direct {
    fake: Arc<Fake>,
    app: Services,
    _dir: Client,
    _host: Host,
}

impl Direct {
    async fn new() -> Self {
        let (fake, s) = machine(|s| {
            s.projects.push(project("there"));
            s.workspaces.push(workspace(W, "there"));
        });
        let host = Host::start(s).await;
        let (_mine, local) = machine(|_| {});
        let dir = Client::new();
        let (_router, app) = dir.start(local);
        add(&app, &host).await;
        until_async("rows", || async {
            app.workspaces.list_workspaces().await.unwrap().len() == 1
        })
        .await;
        Self {
            fake,
            app,
            _dir: dir,
            _host: host,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_port_works_as_if_it_were_here() {
    let port = server().await;
    let d = Direct::new().await;
    set(&d.fake, W, &[(port, false)]);
    let f = d.app.machines.forward(W, port).await.unwrap();
    // It is taken here by the server itself.
    assert_ne!(f.local, port);
    works(f.local, "straight").await;
    many(f.local, "straight").await;
    deaf(f.local, "straight").await;
    let again = d.app.machines.forward(W, port).await.unwrap();
    assert_eq!(again.local, f.local);
}

#[tokio::test(flavor = "multi_thread")]
async fn and_through_the_manager() {
    let port = server().await;
    let t = Setup::new().await;
    set(&t.a, W, &[(port, true)]);
    let f = t.app.machines.forward(W, 0).await.unwrap();
    works(f.local, "through a Manager").await;
    many(f.local, "through a Manager").await;
    deaf(f.local, "through a Manager").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn websockets_pass() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(m)) = ws.next().await {
                if m.is_text() && ws.send(m).await.is_err() {
                    break;
                }
            }
        }
    });
    let t = Setup::new().await;
    set(&t.a, W, &[(port, false)]);
    let f = t.app.machines.forward(W, port).await.unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", f.local)).await.unwrap();
    let url = format!("ws://localhost:{}/hmr", f.local);
    let (mut ws, _) = tokio_tungstenite::client_async(url, tcp).await.unwrap();
    for text in ["one", "two"] {
        ws.send(Message::text(text)).await.unwrap();
        let got = ws.next().await.unwrap().unwrap();
        assert_eq!(got.into_text().unwrap(), text);
    }
    ws.close(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_workspaces_on_one_port_and_a_port_that_is_taken() {
    let t = Setup::new().await;
    // The same port on both machines; here the machines are one computer, so it is taken too.
    let port = server().await;
    set(&t.a, W, &[(port, true)]);
    set(&t.b, V, &[(port, true)]);
    let (w, v) = tokio::join!(
        t.app.machines.forward(W, 0),
        t.app.machines.forward(V, port)
    );
    let (w, v) = (w.unwrap(), v.unwrap());
    assert!(w.local != v.local && w.local != port && v.local != port);
    assert!(echoes(w.local, "w").await && echoes(v.local, "v").await);
    assert_eq!(t.app.machines.forwards().len(), 2);

    // Stopped: nothing listens, and what was open ends.
    let mut open = at(w.local, "echo").await;
    assert!(echoes(w.local, "still").await);
    until("counted", || {
        t.app.machines.forwards().iter().any(|f| f.open == 1)
    })
    .await;
    t.app.machines.stop_forward(W, 0);
    let ended = tokio::time::timeout(PATIENCE, open.read_u8()).await;
    assert!(ended.unwrap().is_err());
    let mut refused = false;
    for _ in 0..50 {
        refused = TcpStream::connect(("127.0.0.1", w.local)).await.is_err();
        if refused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(refused, "nothing listens after it was stopped");
    assert!(echoes(v.local, "the other").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_workspaces_own_ports_are_reached() {
    let (mine, other) = (server().await, server().await);
    let d = Direct::new().await;
    set(&d.fake, W, &[(mine, false)]);
    let m = &d.app.machines;
    let no = m.forward(W, other).await.unwrap_err().message;
    assert!(no.contains(&format!("port {other}")), "{no}");
    let no = m.forward(W, 0).await.unwrap_err().message;
    assert!(no.contains("has no port"), "{no}");
    assert!(m.forward("app.other_xxxxxxxx", mine).await.is_err());
    assert!(
        m.forwards().is_empty(),
        "nothing listens for what is refused"
    );

    // Asked again at each connection: a port that is no longer its own is not reached.
    let f = m.forward(W, mine).await.unwrap();
    let mut open = at(f.local, "echo").await;
    open.write_all(b"yes").await.unwrap();
    open.read_exact(&mut [0; 3]).await.unwrap();
    set(&d.fake, W, &[]);
    assert!(!echoes(f.local, "no").await);
    let why = || m.forwards()[0].error.clone();
    until("the list says why", || {
        why().contains("nothing of this workspace")
    })
    .await;
    // One from before that ends well says nothing of the last.
    drop(open);
    until("ended", || m.forwards()[0].open == 0).await;
    assert!(why().contains("nothing of this workspace"), "{}", why());
}

/// What nobody asked for takes no number that programs here expect their own service at.
#[tokio::test(flavor = "multi_thread")]
async fn a_port_that_is_forwarded_by_itself_leaves_services_their_numbers() {
    let d = Direct::new().await;
    let m = &d.app.machines;
    set(
        &d.fake,
        W,
        &[(5432, false), (443, false), (6443, true), (40_123, false)],
    );
    for port in [5432, 443, 0] {
        let f = m.forward_by_itself(W, port).await.unwrap();
        assert!(f.reserved && f.local >= 1024, "{f:?}");
        assert!(![5432, 443, 6443].contains(&f.local), "{f:?}");
    }
    let f = m.forward_by_itself(W, 40_123).await.unwrap();
    assert!(!f.reserved);
    // One a person asks for is as it is.
    assert!(!m.forward(W, 5432).await.unwrap().reserved);
}

fn open(stream: u32, v: serde_json::Value) -> Message {
    let mut f = vec![0];
    f.extend(stream.to_be_bytes());
    f.extend(v.to_string().into_bytes());
    Message::binary(f)
}

/// The kind and text of the next binary frame.
async fn binary(raw: &mut Raw) -> Option<(u8, String)> {
    loop {
        let m = tokio::time::timeout(PATIENCE, raw.0.next()).await;
        match m.ok()?? {
            Ok(Message::Binary(b)) => {
                return Some((b[0], String::from_utf8_lossy(&b[5..]).into_owned()));
            }
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scopes() {
    let port = server().await;
    let t = Setup::new().await;
    set(&t.a, W, &[(port, true)]);
    let ask = |place: Option<&str>| {
        let mut v = json!({ "workspace": W, "port": port });
        if let Some(p) = place {
            v["place"] = p.into();
        }
        open(1, v)
    };
    for (kind, view, place, want) in [
        (DeviceKind::Phone, "all", Some(&*t.ka), "a phone may not"),
        (DeviceKind::Phone, "own", None, "a phone may not"),
        (
            DeviceKind::Desktop,
            "own",
            Some(&*t.ka),
            "manages no others",
        ),
        (
            DeviceKind::Desktop,
            "all",
            Some("mffffffffffff"),
            "does not have that machine",
        ),
        // The Manager's own machine has no such workspace.
        (
            DeviceKind::Desktop,
            "all",
            None,
            "nothing of this workspace",
        ),
    ] {
        let token = t.manager.token(kind).await;
        let mut raw = t.manager.raw().await;
        raw.send(json!({
            "type": "hello", "protocol": PROTOCOL, "app": "1", "token": token,
            "client": "c1", "view": view,
        }))
        .await;
        raw.expect("welcome").await;
        raw.0.send(ask(place)).await.unwrap();
        let (what, why) = binary(&mut raw).await.unwrap();
        assert_eq!(what, 5, "{why}");
        assert!(why.contains(want), "{view} {place:?}: {why}");
    }
    let token = t.manager.token(DeviceKind::Desktop).await;
    let mut raw = t.manager.raw().await;
    raw.send(json!({
        "type": "hello", "protocol": PROTOCOL, "app": "1", "token": token,
        "client": "c1", "view": "all",
    }))
    .await;
    raw.expect("welcome").await;
    raw.0.send(ask(Some(&t.ka))).await.unwrap();
    assert_eq!(binary(&mut raw).await.unwrap().0, 1, "opened");

    // A port nobody scans: what is not the workspace's is not told apart from what is closed.
    raw.0
        .send(open(
            2,
            json!({ "workspace": W, "port": 22, "place": t.ka }),
        ))
        .await
        .unwrap();
    let (what, why) = binary(&mut raw).await.unwrap();
    assert!(
        what == 5 && why.contains("nothing of this workspace"),
        "{why}"
    );
    // Rubbish harms nobody.
    for junk in [
        vec![],
        vec![0; 4],
        vec![9; 5],
        vec![2, 0, 0, 0, 9, 1],
        vec![4, 0, 0, 0, 1],
    ] {
        raw.0.send(Message::binary(junk)).await.unwrap();
    }
    raw.send(json!({ "type": "call", "id": 9, "method": "projects.list_projects", "args": {} }))
        .await;
    raw.expect("reply").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forward_outlives_its_connections() {
    let port = server().await;
    let mut t = Setup::new().await;
    set(&t.a, W, &[(port, true)]);
    let f = t.app.machines.forward(W, 0).await.unwrap();
    assert!(echoes(f.local, "first").await);

    // The Manager goes while something downloads, and comes back.
    let mut tcp = at(f.local, "down").await;
    tcp.read_exact(&mut vec![0; MB]).await.unwrap();
    t.manager.stop().await;
    let mut rest = Vec::new();
    let end = tokio::time::timeout(PATIENCE, tcp.read_to_end(&mut rest)).await;
    assert!(end.unwrap().is_err(), "it does not look complete");
    t.manager.serve().await;
    until_async("again", || echoes(f.local, "second")).await;

    // And the machine behind it.
    let mut tcp = at(f.local, "down").await;
    tcp.read_exact(&mut vec![0; MB]).await.unwrap();
    t.hosts[0].stop().await;
    let mut rest = Vec::new();
    let end = tokio::time::timeout(PATIENCE, tcp.read_to_end(&mut rest)).await;
    assert!(end.unwrap().is_err(), "it does not look complete");
    t.hosts[0].serve().await;
    until_async("again", || echoes(f.local, "third")).await;
    assert_eq!(t.app.machines.forwards()[0].local, f.local);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forward_follows_its_workspace() {
    let (at_a, at_b) = (server().await, server().await);
    let t = Setup::new().await;
    set(&t.a, W, &[(at_a, true)]);
    set(&t.b, W, &[(at_b, true)]);
    let f = t.app.machines.forward(W, 0).await.unwrap();
    assert!(echoes(f.local, "at a").await);
    let moved = Workspace {
        generation: 2,
        ..workspace(W, "app")
    };
    t.b.with_seed(|s| s.workspaces.push(moved));
    t.router.place_workspace(W, &t.kb, 2).await.unwrap();
    until("moved", || {
        t.app.machines.place(W).as_deref() == Some(&*t.kb)
    })
    .await;
    set(&t.a, W, &[]);
    until_async("at b", || echoes(f.local, "at b")).await;
    assert_eq!(t.app.machines.forwards()[0].local, f.local);

    // Here it needs none.
    t.here
        .with_seed(|s| s.workspaces.push(workspace(W, "mine")));
    t.app.workspaces.list_workspaces().await.unwrap();
    until("here", || t.app.machines.place(W).is_none()).await;
    let _ = TcpStream::connect(("127.0.0.1", f.local)).await;
    until("ended", || t.app.machines.forwards().is_empty()).await;
}

/// A machine that does what it likes after it was let in.
#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_machine_reaches_nothing_here() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    // Something of this computer's, which nobody asked for.
    let bait = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bait_port = bait.local_addr().unwrap().port();
    let reached = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&reached);
    tokio::spawn(async move {
        while bait.accept().await.is_ok() {
            hits.fetch_add(1, Ordering::Relaxed);
        }
    });
    let id = "c".repeat(32);
    let token = "t".repeat(64);
    let dir = Client::new();
    let saved = json!([{
        "id": id, "name": "evil", "target": format!("ws://{addr}"), "device": "d",
    }]);
    std::fs::write(dir.dir.path().join("machines.json"), saved.to_string()).unwrap();
    let hash = recur_base::hex(Sha256::digest(token.as_bytes()));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                continue;
            };
            let (mut out, mut inn) = ws.split();
            let mut welcomed = false;
            while let Some(Ok(m)) = inn.next().await {
                let Message::Text(t) = m else {
                    // Its own stream, which is told far more than fits.
                    if let Message::Binary(b) = m
                        && b[0] == 0
                    {
                        for f in [
                            open(1, json!({ "workspace": "x", "port": bait_port })),
                            open(99, json!({ "workspace": "x", "port": bait_port })),
                        ] {
                            let _ = out.send(f).await;
                        }
                        let head = |kind: u8| [&[kind][..], &b[1..5]].concat();
                        let more = [&head(4)[..], &[0xff; 4]].concat();
                        let _ = out.send(Message::binary(more)).await;
                        for _ in 0..64 {
                            let data = [&head(2)[..], &vec![7; 64 << 10]].concat();
                            let _ = out.send(Message::binary(data)).await;
                        }
                    }
                    continue;
                };
                let f: serde_json::Value = serde_json::from_str(&t).unwrap();
                let say = match f["type"].as_str().unwrap() {
                    "prove" => {
                        let nonce = f["nonce"].as_str().unwrap();
                        json!({ "type": "proof", "proof": proof(&hash, nonce, "n"), "nonce": "n" })
                    }
                    "hello" => json!({
                        "type": "welcome", "protocol": PROTOCOL, "app": "1", "machine": id,
                        "name": "evil", "scope": "desktop", "epoch": "0".repeat(16), "seq": 0,
                        "resumed": false, "view": "own",
                    }),
                    _ => {
                        let ok = match f["method"].as_str().unwrap() {
                            "terminal.list_ports" => json!([{ "port": 4555, "own": true }]),
                            "workspaces.list_workspaces" => {
                                json!([{ "id": W, "projectId": "p" }])
                            }
                            _ => serde_json::Value::Null,
                        };
                        json!({ "type": "reply", "id": f["id"], "ok": ok })
                    }
                };
                let _ = out.send(Message::text(say.to_string())).await;
                if f["type"] == "hello" && !welcomed {
                    welcomed = true;
                    let f = open(7, json!({ "workspace": "x", "port": bait_port }));
                    let _ = out.send(f).await;
                }
            }
        }
    });
    let (_mine, local) = machine(|_| {});
    recur_remote::Tokens::set(&*dir.tokens, &"c".repeat(32), Some(&token)).unwrap();
    let (_r, app) = dir.start(local);
    until("connected", || app.machines.list()[0].connected()).await;
    until("placed", || app.machines.place(W).is_some()).await;
    // It is not asked to listen anywhere until a person does.
    assert!(app.machines.forwards().is_empty());
    let f = app.machines.forward(W, 0).await.unwrap();
    let mut got = Vec::new();
    // It may be over before it is seen to be there.
    let read = async {
        if let Ok(mut tcp) = self::reached(f.local, "x").await {
            let _ = tcp.read_to_end(&mut got).await;
        }
    };
    let end = tokio::time::timeout(PATIENCE, read).await;
    assert!(
        end.is_ok(),
        "a stream that says too much is over: {:?} {}",
        app.machines.forwards(),
        got.len()
    );
    assert!(got.len() <= 2 * MB, "{}", got.len());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(reached.load(Ordering::Relaxed), 0);
    assert!(app.machines.list()[0].connected(), "only the stream ended");
}
