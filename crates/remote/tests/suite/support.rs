//! A host on a loopback port, and raw and real clients for it.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt as _, StreamExt as _};
use recur_remote::{
    ClientHooks, DeviceKind, Devices, Limits, Options, PROTOCOL, PairRequest, PassThrough,
    RemoteClient, Router, Server, Target, pair,
};
use recur_services::events::InboxUpdated;
use recur_services::{AppEvent, Services};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

pub struct Host {
    pub dir: tempfile::TempDir,
    pub devices: Arc<Devices>,
    pub services: Services,
    pub server: Option<Server>,
    pub addr: SocketAddr,
    hooks: Arc<dyn ClientHooks>,
    limits: Limits,
    router: Option<Arc<Router>>,
}

/// Where to listen: below the ports that connections are given, so that it can be had again after
/// a restart, and no other test's while this process lives.
pub fn own_addr() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("recur-test-ports");
    std::fs::create_dir_all(&dir).unwrap();
    loop {
        let n = std::process::id() * 37 + NEXT.fetch_add(1, Ordering::Relaxed);
        let addr = SocketAddr::from(([127, 0, 0, 1], 20_000 + (n % 10_000) as u16));
        let held = std::fs::File::create(dir.join(addr.port().to_string())).unwrap();
        if held.try_lock().is_ok() && std::net::TcpListener::bind(addr).is_ok() {
            std::mem::forget(held);
            return addr;
        }
    }
}

/// Listens where a host did. A process that is being started may have a copy of its listener until
/// it runs.
pub async fn bind(addr: SocketAddr) -> TcpListener {
    let end = Instant::now() + PATIENCE;
    loop {
        match TcpListener::bind(addr).await {
            Ok(l) => return l,
            Err(e) => assert!(Instant::now() < end, "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn claims(machine_id: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let stored = json!({ "machineId": machine_id }).to_string();
    std::fs::write(dir.path().join("remote.json"), stored).unwrap();
    dir
}

impl Host {
    pub async fn start(services: Services) -> Self {
        Self::with(services, Limits::default(), None).await
    }

    pub async fn with(
        services: Services,
        limits: Limits,
        hooks: Option<Arc<dyn ClientHooks>>,
    ) -> Self {
        Self::in_dir(tempfile::tempdir().unwrap(), services, limits, hooks).await
    }

    /// A host that says it is `machine_id`.
    pub async fn claiming(services: Services, machine_id: &str) -> Self {
        Self::in_dir(claims(machine_id), services, Limits::default(), None).await
    }

    /// A Manager: serves `services`, its own, and every machine `router` has.
    pub async fn manager(services: Services, router: &Arc<Router>, machine_id: &str) -> Self {
        let dir = claims(machine_id);
        let mut host = Self::not_served(dir, services, Limits::default(), None);
        host.router = Some(Arc::clone(router));
        let devices = Arc::clone(&host.devices);
        router.set_paired(move |id| devices.exists(id));
        host.serve().await;
        host
    }

    async fn in_dir(
        dir: tempfile::TempDir,
        services: Services,
        limits: Limits,
        hooks: Option<Arc<dyn ClientHooks>>,
    ) -> Self {
        let mut host = Self::not_served(dir, services, limits, hooks);
        host.serve().await;
        host
    }

    fn not_served(
        dir: tempfile::TempDir,
        services: Services,
        limits: Limits,
        hooks: Option<Arc<dyn ClientHooks>>,
    ) -> Self {
        Self {
            devices: Arc::new(Devices::open(dir.path()).unwrap()),
            hooks: hooks.unwrap_or_else(|| Arc::new(PassThrough(services.clone()))),
            services,
            server: None,
            addr: own_addr(),
            limits,
            dir,
            router: None,
        }
    }

    /// Serves (again) on the same port, as a restarted host does.
    pub async fn serve(&mut self) {
        let end = Instant::now() + PATIENCE;
        let server = loop {
            let started = Server::start(
                self.services.clone(),
                Arc::clone(&self.devices),
                Arc::clone(&self.hooks),
                Options {
                    listen: Some(self.addr),
                    router: self.router.clone(),
                    agents: None,
                    relay: None,
                    allow_unencrypted: false,
                    name: "host".into(),
                    app: "1.2.3".into(),
                    data_dir: self.dir.path().to_owned(),
                    limits: self.limits.clone(),
                },
            );
            match started.await {
                Ok(server) => break server,
                // As in [`bind`].
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < end => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("{e}"),
            }
        };
        self.addr = server.addr();
        self.server = Some(server);
    }

    pub async fn stop(&mut self) {
        self.server.take().unwrap().stop().await;
    }

    pub fn target(&self) -> Target {
        Target::parse(&format!("ws://{}", self.addr)).unwrap()
    }

    /// A new device's token.
    pub async fn token(&self, kind: DeviceKind) -> String {
        let code = self.devices.new_code(kind).unwrap();
        let req = PairRequest {
            code,
            name: "Test".into(),
            kind: kind.as_str().into(),
        };
        pair(&self.target(), &req).await.unwrap().token
    }

    pub async fn client(&self, kind: DeviceKind) -> Arc<RemoteClient> {
        let token = self.token(kind).await;
        let client =
            RemoteClient::connect(&tokio::runtime::Handle::current(), self.target(), token);
        client.connected().await.unwrap();
        client
    }

    /// A client that prefixes this host's ids.
    pub async fn machine_client(&self, kind: DeviceKind) -> Arc<RemoteClient> {
        let token = self.token(kind).await;
        let client = RemoteClient::connect_machine(
            &tokio::runtime::Handle::current(),
            self.target(),
            token,
            &self.devices.machine_id(),
        )
        .unwrap();
        client.connected().await.unwrap();
        client
    }

    pub async fn raw(&self) -> Raw {
        Raw::open(self.addr).await
    }
}

pub trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Io for T {}

/// A client speaking frames by hand.
pub struct Raw(pub WebSocketStream<Box<dyn Io>>);

impl Raw {
    pub async fn open(addr: SocketAddr) -> Self {
        Self::open_at(addr, "/ws").await
    }

    pub async fn open_at(addr: SocketAddr, path: &str) -> Self {
        let tcp: Box<dyn Io> = Box::new(TcpStream::connect(addr).await.unwrap());
        let (ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}{path}"), tcp)
            .await
            .unwrap();
        Self(ws)
    }

    pub async fn send(&mut self, v: Value) {
        self.0.send(Message::text(v.to_string())).await.unwrap();
    }

    /// The next frame; `None` once closed.
    pub async fn next(&mut self) -> Option<Value> {
        loop {
            let msg = tokio::time::timeout(PATIENCE, self.0.next())
                .await
                .expect("a frame in time")?;
            match msg {
                Ok(Message::Text(t)) => return Some(serde_json::from_str(&t).unwrap()),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    /// The next frame of `kind`, skipping others.
    pub async fn expect(&mut self, kind: &str) -> Value {
        loop {
            let f = self
                .next()
                .await
                .unwrap_or_else(|| panic!("closed before {kind}"));
            if f["type"] == kind {
                return f;
            }
        }
    }

    pub async fn hello(&mut self, token: &str, client: &str, last: Value) -> Value {
        self.send(json!({
            "type": "hello", "protocol": PROTOCOL, "app": "1.2.3",
            "token": token, "client": client, "last": last,
        }))
        .await;
        self.next().await.unwrap_or(Value::Null)
    }

    pub async fn call(&mut self, id: u64, method: &str, args: Value) -> Value {
        self.send(json!({ "type": "call", "id": id, "method": method, "args": args }))
            .await;
        loop {
            let f = self.expect("reply").await;
            if f["id"] == id {
                return f;
            }
        }
    }
}

/// Longer than what is tried again by itself takes to be.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until `ok` holds.
pub async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !ok() {
        assert!(Instant::now() < end, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until a client that is connected to these machines has read every list of theirs once.
pub async fn lists_read(client: &Services, machines: &[&Services]) {
    let mut told = client.subscribe();
    let mark = |n: usize| Some(9000 + n as i64);
    for (n, s) in machines.iter().enumerate() {
        // It is told of once its list is read, which is after all that was to be read before.
        s.emit(AppEvent::InboxUpdated(InboxUpdated { unread: mark(n) }));
    }
    let mut left: BTreeSet<usize> = (0..machines.len()).collect();
    let read = async {
        while !left.is_empty() {
            if let AppEvent::InboxUpdated(e) = told.recv().await.unwrap() {
                left.retain(|n| mark(*n) != e.unread);
            }
        }
    };
    let read = tokio::time::timeout(PATIENCE, read).await;
    assert!(read.is_ok(), "never read: {left:?}");
}
