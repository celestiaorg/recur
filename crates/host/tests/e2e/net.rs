//! A TCP proxy that is slow, silent or gone on demand, and a phone that speaks frames by hand.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use recur_remote::{PROTOCOL, PairRequest, Target, pair};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct State {
    /// Stop forwarding, with the sockets left open.
    silent: AtomicBool,
    sever: Notify,
    /// Microseconds each way.
    delay: AtomicU64,
    /// Bytes per second toward the client; 0 is no limit.
    rate: AtomicU64,
    down: AtomicU64,
    up: AtomicU64,
    conns: AtomicU64,
}

#[derive(Clone)]
pub struct Proxy {
    pub addr: String,
    state: Arc<State>,
    to: Arc<Mutex<String>>,
}

impl Proxy {
    pub async fn start(to: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy = Self {
            addr: listener.local_addr().expect("addr").to_string(),
            state: Arc::default(),
            to: Arc::new(Mutex::new(to.to_owned())),
        };
        let me = proxy.clone();
        tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                let to = me.to.lock().clone();
                tokio::spawn(join(Arc::clone(&me.state), near, to));
            }
        });
        proxy
    }

    pub fn target(&self) -> String {
        format!("ws://{}", self.addr)
    }

    pub fn delay(&self, each_way: Duration) {
        let us = u64::try_from(each_way.as_micros()).expect("micros");
        self.state.delay.store(us, Ordering::Relaxed);
    }

    pub fn rate(&self, bytes_per_second: u64) {
        self.state.rate.store(bytes_per_second, Ordering::Relaxed);
    }

    pub fn silence(&self, on: bool) {
        self.state.silent.store(on, Ordering::Relaxed);
    }

    /// Resets every open connection.
    pub fn sever(&self) {
        self.state.sever.notify_waiters();
    }

    /// Bytes toward the client and toward the host so far.
    pub fn bytes(&self) -> (u64, u64) {
        let s = &self.state;
        (s.down.load(Ordering::Relaxed), s.up.load(Ordering::Relaxed))
    }

    pub fn connections(&self) -> u64 {
        self.state.conns.load(Ordering::Relaxed)
    }
}

async fn join(state: Arc<State>, near: TcpStream, to: String) {
    let Ok(far) = TcpStream::connect(to).await else {
        return;
    };
    state.conns.fetch_add(1, Ordering::Relaxed);
    let _ = (near.set_nodelay(true), far.set_nodelay(true));
    let (nr, nw) = near.into_split();
    let (fr, fw) = far.into_split();
    tokio::select! {
        () = state.sever.notified() => {}
        () = pump(&state, nr, fw, false) => {}
        () = pump(&state, fr, nw, true) => {}
    }
}

async fn pump(
    state: &State,
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    down: bool,
) {
    let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(64);
    let read = async {
        let mut buf = vec![0; 16 * 1024];
        loop {
            match from.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    let delay = Duration::from_micros(state.delay.load(Ordering::Relaxed));
                    let part = buf[..n].to_vec();
                    if tx.send((Instant::now() + delay, part)).await.is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    };
    let write = async {
        while let Some((at, part)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            while state.silent.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let rate = state.rate.load(Ordering::Relaxed);
            if down && rate > 0 {
                tokio::time::sleep(Duration::from_secs_f64(part.len() as f64 / rate as f64)).await;
            }
            let n = part.len() as u64;
            if to.write_all(&part).await.is_err() {
                return;
            }
            let count = if down { &state.down } else { &state.up };
            count.fetch_add(n, Ordering::Relaxed);
        }
    };
    tokio::join!(read, write);
}

/// A paired phone.
pub struct Phone {
    ws: WebSocketStream<TcpStream>,
    next: u64,
    /// Events so far: name and data.
    pub events: Vec<(String, Value)>,
}

impl Phone {
    pub async fn pair(addr: &str, code: &str) -> Self {
        let req = PairRequest {
            code: code.to_owned(),
            name: "Phone".into(),
            kind: "phone".into(),
        };
        let target = Target::parse(&format!("ws://{addr}")).expect("target");
        let token = pair(&target, &req).await.expect("paired").token;
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let (ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/ws"), tcp)
            .await
            .expect("upgrade");
        let mut phone = Self {
            ws,
            next: 1,
            events: Vec::new(),
        };
        phone
            .send(
                json!({"type": "hello", "protocol": PROTOCOL, "app": "1.0.0",
                "token": token, "client": "phone1", "last": null, "view": "all"}),
            )
            .await;
        assert_eq!(phone.frame().await["type"], "welcome");
        phone
    }

    async fn send(&mut self, v: Value) {
        self.ws
            .send(Message::text(v.to_string()))
            .await
            .expect("send");
    }

    async fn frame(&mut self) -> Value {
        loop {
            let next = tokio::time::timeout(crate::desk::PATIENCE, self.ws.next());
            let msg = next.await.expect("a frame in time").expect("open");
            let Message::Text(t) = msg.expect("a frame") else {
                continue;
            };
            let f: Value = serde_json::from_str(&t).expect("json");
            if f["type"] == "event" {
                let name = f["name"].as_str().unwrap_or_default().to_owned();
                self.events.push((name, f["data"].clone()));
            }
            return f;
        }
    }

    /// Sends a call without waiting for its answer.
    pub async fn begin(&mut self, method: &str, args: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.send(json!({"type": "call", "id": id, "method": method, "args": args}))
            .await;
        id
    }

    pub async fn call(&mut self, method: &str, args: Value) -> Result<Value, String> {
        let id = self.begin(method, args).await;
        let end = Instant::now() + crate::desk::PATIENCE;
        loop {
            assert!(Instant::now() < end, "{method} is not answered");
            let f = self.frame().await;
            if f["type"] == "reply" && f["id"] == id {
                return match &f["error"] {
                    Value::Null => Ok(f["ok"].clone()),
                    e => Err(e["message"].as_str().unwrap_or_default().to_owned()),
                };
            }
        }
    }

    /// Reads until an event `f` takes.
    pub async fn wait(&mut self, what: &str, f: impl Fn(&str, &Value) -> bool) -> Value {
        let end = Instant::now() + crate::desk::PATIENCE;
        loop {
            if let Some((_, d)) = self.events.iter().find(|(n, d)| f(n, d)) {
                return d.clone();
            }
            assert!(Instant::now() < end, "no {what}: {:?}", self.events);
            self.frame().await;
        }
    }

    /// Events that come within `d`.
    pub async fn listen(&mut self, d: Duration) {
        let _ = tokio::time::timeout(d, async {
            loop {
                self.frame().await;
            }
        })
        .await;
    }
}
