//! A dev server in a terminal of a real host, at localhost here: straight and through a Manager,
//! with each process killed under it.

use std::time::{Duration, Instant};

use recur_domain::Workspace;
use recur_services::Services;
use recur_services::api::WorkspacePort;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::desk::{Desk, PATIENCE, until};
use crate::host::own_port;
use crate::kit::Kit;
use crate::manager::world;
use crate::net::Proxy;
use crate::numbers::spread;

const MB: usize = 1 << 20;

/// `GET /n`: n bytes. `GET /events`: five events, each after a byte for the one before. `POST`: how much came.
const SERVER: &str = r#"
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def start(self, n=None):
        self.send_response(200)
        if n is not None: self.send_header("Content-Length", str(n))
        self.end_headers()
    def do_GET(self):
        if self.path == "/events":
            self.start()
            for i in range(5):
                self.wfile.write(b"data: %d\n\n" % i); self.wfile.flush(); self.rfile.read(1)
            return
        n = int(self.path[1:]); self.start(n)
        while n > 0:
            m = min(n, 1 << 20); self.wfile.write(b"x" * m); n -= m
    def do_POST(self):
        n = left = int(self.headers["Content-Length"])
        while left > 0: left -= len(self.rfile.read(min(left, 1 << 20)))
        body = str(n).encode(); self.start(len(body)); self.wfile.write(body)
ThreadingHTTPServer.request_queue_size = 128
s = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
s.daemon_threads = True
s.serve_forever()
"#;

async fn ask(local: u16, request: &str, body: usize) -> std::io::Result<(TcpStream, Vec<u8>)> {
    let mut tcp = TcpStream::connect(("127.0.0.1", local)).await?;
    tcp.set_nodelay(true)?;
    let head = format!(
        "{request} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {body}\r\n\r\n"
    );
    tcp.write_all(head.as_bytes()).await?;
    let mut sent = 0;
    while sent < body {
        let n = MB.min(body - sent);
        tcp.write_all(&vec![7; n]).await?;
        sent += n;
    }
    let mut first = vec![0; 64 << 10];
    let n = tcp.read(&mut first).await?;
    first.truncate(n);
    Ok((tcp, first))
}

/// The bytes of an answer's body; an error when it was cut short.
async fn get(local: u16, n: usize) -> std::io::Result<usize> {
    let (mut tcp, mut got) = ask(local, &format!("GET /{n}"), 0).await?;
    let mut buf = vec![0; 256 << 10];
    let mut all = got.len();
    let head = loop {
        if let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let m = tcp.read(&mut buf).await?;
        if m == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend(&buf[..m]);
        all += m;
    };
    loop {
        match tcp.read(&mut buf).await? {
            0 => break,
            m => all += m,
        }
    }
    match all - head {
        m if m == n => Ok(m),
        _ => Err(std::io::ErrorKind::UnexpectedEof.into()),
    }
}

async fn post(local: u16, n: usize) -> String {
    let (mut tcp, mut got) = ask(local, "POST /", n).await.expect("posted");
    tcp.read_to_end(&mut got).await.expect("answered");
    let got = String::from_utf8_lossy(&got).into_owned();
    got.rsplit("\r\n\r\n").next().unwrap_or_default().to_owned()
}

/// Runs the server in a terminal of the workspace, on `port` as the shell has it.
async fn serve(s: &Services, ws: &Workspace, port: &str) -> String {
    let t = s.terminal.open_terminal(&ws.id, 80, 24).await;
    let id = t.expect("terminal").id;
    let file = std::path::Path::new(&ws.worktree_path).join("server.py");
    std::fs::write(file, SERVER).expect("server");
    let line = format!("python3 server.py {port}\n");
    s.terminal.write_terminal(&id, &line).await.expect("typed");
    id
}

async fn ports(s: &Services, ws: &Workspace) -> Vec<WorkspacePort> {
    s.terminal.list_ports(&ws.id).await.expect("ports")
}

async fn listens(s: &Services, ws: &Workspace, port: u16) {
    until("it listens", || async {
        let all = ports(s, ws).await;
        all.iter()
            .any(|p| p.port == port && p.process.to_lowercase().contains("python"))
    })
    .await;
}

async fn events_come_one_by_one(local: u16) {
    let (mut tcp, mut got) = ask(local, "GET /events", 0).await.expect("events");
    let mut buf = [0; 1024];
    for i in 0..5 {
        let event = format!("data: {i}");
        while !String::from_utf8_lossy(&got).contains(&event) {
            let read = tokio::time::timeout(PATIENCE, tcp.read(&mut buf)).await;
            let n = read.expect("each as it comes").expect("event");
            assert!(n > 0, "{event}");
            got.extend(&buf[..n]);
        }
        tcp.write_all(b".").await.expect("the next");
    }
}

fn run(f: impl Future<Output = ()>) {
    tokio::runtime::Runtime::new().expect("runtime").block_on(f);
}

#[test]
fn a_dev_server_of_a_terminal_there_is_at_localhost_here() {
    run(async {
        let mut st = Kit::Harness.stage(true).await;
        let s = st.desk.services.clone();
        let ws = st.desk.workspace(&st.project, "ports").await;
        let own = u16::try_from(ws.port).expect("port");
        assert!(own > 0);
        let before = ports(&s, &ws).await;
        assert!(before.len() == 1 && before[0].own && !before[0].listening);

        serve(&s, &ws, "$RECUR_PORT").await;
        let other = own_port();
        let second = serve(&s, &ws, &other.to_string()).await;
        listens(&s, &ws, own).await;
        listens(&s, &ws, other).await;
        let all = ports(&s, &ws).await;
        assert!(all[0].own && all[0].port == own, "{all:?}");

        let f = s.machines.forward(&ws.id, 0).await.expect("forwarded");
        let g = s.machines.forward(&ws.id, other).await.expect("forwarded");
        // Both computers are this one, so both ports are taken here.
        assert!(f.local != own && g.local != other && f.local != g.local);
        assert_eq!(get(f.local, 20 * MB).await.expect("got"), 20 * MB);
        assert_eq!(post(g.local, 20 * MB).await, (20 * MB).to_string());
        events_come_one_by_one(f.local).await;

        // Something else of that machine, which a terminal there would reach and nobody asked for.
        let stranger = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = stranger.local_addr().expect("addr").port();
        let no = s.machines.forward(&ws.id, port).await.expect_err("refused");
        assert!(no.message.contains(&port.to_string()), "{no:?}");

        // Its program ended: there is nothing to reach.
        s.terminal.close_terminal(&second).await.expect("closed");
        until("refused", || async { get(g.local, 1).await.is_err() }).await;
        assert!(get(f.local, 1).await.is_ok(), "the other goes on");

        // The host dies in the middle of a download and comes back.
        let download = tokio::spawn(get(f.local, 2000 * MB));
        tokio::time::sleep(Duration::from_millis(300)).await;
        st.host.kill();
        let cut = tokio::time::timeout(Duration::from_secs(20), download).await;
        assert!(cut.expect("ended").expect("task").is_err());
        // What ran in its terminals may outlive it.
        let addr = st.addr.clone();
        st.host.restart(&addr);
        st.desk.connected().await;
        serve(&s, &ws, "$RECUR_PORT").await;
        until("again", || async { get(f.local, MB).await.is_ok() }).await;
        assert!(s.machines.forwards().iter().any(|x| x.local == f.local));

        // This side's end: nothing listens here any more.
        st.desk.die();
        until("gone", || async {
            TcpStream::connect(("127.0.0.1", f.local)).await.is_err()
        })
        .await;
    });
}

#[test]
fn and_through_a_manager_whose_processes_die() {
    run(async {
        let mut w = world(true).await;
        let s = w.desk.services.clone();
        let ws = w.workspace(&w.ka, "ports").await;
        serve(&s, &ws, "$RECUR_PORT").await;
        listens(&s, &ws, u16::try_from(ws.port).expect("port")).await;
        let f = s.machines.forward(&ws.id, 0).await.expect("forwarded");
        assert_eq!(get(f.local, 20 * MB).await.expect("got"), 20 * MB);
        assert_eq!(post(f.local, 20 * MB).await, (20 * MB).to_string());
        events_come_one_by_one(f.local).await;
        let many = (0..100).map(|_| get(f.local, 10_000));
        let many = futures::future::join_all(many).await;
        assert!(many.iter().all(Result::is_ok), "{many:?}");

        let download = tokio::spawn(get(f.local, 2000 * MB));
        tokio::time::sleep(Duration::from_millis(300)).await;
        w.manager.kill();
        let cut = tokio::time::timeout(Duration::from_secs(20), download).await;
        assert!(cut.expect("ended").expect("task").is_err());
        let at = w.at.clone();
        w.manager.restart(&at[0]);
        until("again", || async { get(f.local, MB).await.is_ok() }).await;

        let download = tokio::spawn(get(f.local, 2000 * MB));
        tokio::time::sleep(Duration::from_millis(300)).await;
        w.a.kill();
        let cut = tokio::time::timeout(Duration::from_secs(20), download).await;
        assert!(cut.expect("ended").expect("task").is_err());
        w.a.restart(&at[1]);
        until("connected", || async { w.desk.state(&w.ka) }).await;
        serve(&s, &ws, "$RECUR_PORT").await;
        until("again", || async { get(f.local, MB).await.is_ok() }).await;
    });
}

async fn measure(what: &str, s: &Services, ws: &Workspace) {
    let f = s.machines.forward(&ws.id, 0).await.expect("forwarded");
    let mut took = Vec::new();
    for _ in 0..60 {
        let t = Instant::now();
        get(f.local, 100).await.expect("got");
        took.push(t.elapsed());
    }
    spread(
        &format!("{what}: a small answer, connection included"),
        took,
    );
    for (dir, n) in [("down", 100 * MB), ("up", 100 * MB)] {
        let n = if what.contains("ms") { n / 10 } else { n };
        let t = Instant::now();
        match dir {
            "down" => assert_eq!(get(f.local, n).await.expect("got"), n),
            _ => assert_eq!(post(f.local, n).await, n.to_string()),
        }
        let rate = n as f64 / MB as f64 / t.elapsed().as_secs_f64();
        println!("{what}: {} MB {dir} at {rate:.1} MB/s", n / MB);
    }
    let t = Instant::now();
    let many = (0..200).map(|_| get(f.local, 1000));
    let many = futures::future::join_all(many).await;
    assert!(many.iter().all(Result::is_ok));
    println!("{what}: 200 connections at once {:?}", t.elapsed());
}

/// `cargo nextest run --release -p recur-host --run-ignored only --no-capture -E 'test(ports::)'`
#[test]
#[ignore = "measures"]
fn what_a_port_costs() {
    run(async {
        let st = Kit::Harness.stage(true).await;
        let ws = st.desk.workspace(&st.project, "ports").await;
        serve(&st.desk.services, &ws, "$RECUR_PORT").await;
        let own = u16::try_from(ws.port).expect("port");
        listens(&st.desk.services, &ws, own).await;
        let mut took = Vec::new();
        for _ in 0..60 {
            let t = Instant::now();
            get(own, 100).await.expect("got");
            took.push(t.elapsed());
        }
        spread("without a forward: a small answer", took);
        let mut took = Vec::new();
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let t = Instant::now();
            ports(&st.desk.services, &ws).await;
            took.push(t.elapsed());
        }
        spread("looking at the ports", took);
        measure("straight", &st.desk.services, &ws).await;
        for rtt in [40, 150] {
            let p = Proxy::start(&st.addr).await;
            p.delay(Duration::from_millis(rtt / 2));
            let far = Desk::pair(&st.host, &p.target()).await;
            until("rows", || async {
                let all = far.services.workspaces.list_workspaces().await;
                all.is_ok_and(|all| all.iter().any(|w| w.id == ws.id))
            })
            .await;
            measure(&format!("{rtt} ms"), &far.services, &ws).await;
        }
    });
    run(async {
        let w = world(true).await;
        let ws = w.workspace(&w.ka, "ports").await;
        serve(&w.desk.services, &ws, "$RECUR_PORT").await;
        let own = u16::try_from(ws.port).expect("port");
        listens(&w.desk.services, &ws, own).await;
        measure("through a Manager", &w.desk.services, &ws).await;
    });
}
