//! Phones on Recur's website and other desktops reach the host over iroh: the same hello, calls
//! and revocation as on `/ws`. Through a relay on loopback, so nothing leaves the machine.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, RelayConfig, RelayMode, RelayUrl};
use iroh_relay::server::{
    Access, AccessControl, ClientRequest, RelayConfig as Served, RelayUrls, Server as RelayServer,
    ServerConfig,
};
use recur_phone_link::{ALPN_PAIR, ALPN_WS};
use recur_platform::pairing::{self, Peer};
use recur_remote::{
    ConnState, DeviceKind, Devices, Limits, Options, PassThrough, Relay, RemoteClient, Server,
    Target,
};
use recur_services::fake::{Fake, Overrides};
use serde_json::{Value, json};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

use crate::support::{Io, Raw, until};

struct P2pHost {
    dir: tempfile::TempDir,
    devices: Arc<Devices>,
    server: Server,
    relay: Relay,
    _relay: RelayServer,
    /// Endpoints the relay turned away.
    denied: Arc<AtomicUsize>,
}

/// A relay that admits only who has its login, as a paid one does.
#[derive(Debug)]
struct Login(String, Arc<AtomicUsize>);

impl AccessControl for Login {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        if request.auth_token().as_deref() == Some(self.0.as_str()) {
            return Access::Allow;
        }
        self.1.fetch_add(1, Ordering::SeqCst);
        Access::Deny { reason: None }
    }
}

/// A relay on loopback, over plain HTTP, with `login` if it needs one.
async fn relay(login: Option<&str>) -> (RelayServer, Relay, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url: RelayUrl = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let mut relay = Served::from_http_listener(listener).unwrap();
    relay.relay_urls = Some(RelayUrls::new([url.clone()]).unwrap());
    let denied = Arc::new(AtomicUsize::new(0));
    if let Some(l) = login {
        relay.access = Arc::new(Login(l.to_owned(), Arc::clone(&denied)));
    }
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = RelayServer::spawn(config).await.unwrap();
    (server, Relay::At(url, login.map(str::to_owned)), denied)
}

async fn serve(dir: &tempfile::TempDir, devices: &Arc<Devices>, relay: &Relay) -> Server {
    let services = Fake::fresh(Overrides::default()).services();
    let opts = Options {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        router: None,
        agents: None,
        relay: Some(relay.clone()),
        allow_unencrypted: false,
        name: "host".into(),
        app: "1.2.3".into(),
        data_dir: dir.path().to_owned(),
        limits: Limits::default(),
    };
    let hooks = Arc::new(PassThrough(services.clone()));
    Server::start(services, Arc::clone(devices), hooks, opts)
        .await
        .unwrap()
}

async fn host() -> P2pHost {
    host_with(None).await
}

async fn host_with(login: Option<&str>) -> P2pHost {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (relay_server, relay, denied) = relay(login).await;
    let server = serve(&dir, &devices, &relay).await;
    P2pHost {
        dir,
        devices,
        server,
        relay,
        _relay: relay_server,
        denied,
    }
}

impl P2pHost {
    fn url(&self) -> RelayUrl {
        self.relay.url().unwrap().clone()
    }

    /// As the browser does: by NodeId, through the relay only, with the relay's login when
    /// `login`.
    async fn browser(&self, login: bool) -> Endpoint {
        let mut relay = RelayConfig::from(self.url());
        if let Some(t) = self.relay.token().filter(|_| login) {
            relay = relay.with_auth_token(t);
        }
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Custom([relay].into_iter().collect()))
            .clear_ip_transports()
            .bind()
            .await
            .unwrap()
    }

    fn addr(&self) -> EndpointAddr {
        EndpointAddr::new(self.server.p2p().unwrap().id).with_relay_url(self.url())
    }

    async fn dial(&self, alpn: &[u8]) -> (Endpoint, Connection) {
        let ep = self.browser(true).await;
        let conn = ep.connect(self.addr(), alpn).await.unwrap();
        (ep, conn)
    }

    async fn pair(&self, body: Value) -> Value {
        let (_ep, conn) = self.dial(ALPN_PAIR).await;
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(body.to_string().as_bytes()).await.unwrap();
        send.finish().unwrap();
        serde_json::from_slice(&recv.read_to_end(1 << 16).await.unwrap()).unwrap()
    }

    async fn phone(&self) -> String {
        let code = self.devices.new_code(DeviceKind::Phone).unwrap();
        let paired = self
            .pair(json!({ "code": code, "name": "Phone", "kind": "phone" }))
            .await;
        paired["token"].as_str().expect("a token").to_owned()
    }

    /// The link Pair a desktop shows, as the other desktop reads it.
    fn link(&self, kind: DeviceKind) -> (Target, String) {
        let code = self.devices.new_code(kind).unwrap();
        let node = self.server.p2p().unwrap().id.to_string();
        let relay = self.url().to_string();
        let peer = Peer {
            node: &node,
            relay: Some(&relay),
            token: self.relay.token(),
        };
        let (link, _) = pairing::link(false, &code, "127.0.0.1:7391", None, Some(peer));
        let (target, code) = pairing::parse_link(&link.unwrap()).unwrap();
        (Target::parse(&target).unwrap(), code)
    }

    async fn desktop(&self) -> (Target, Arc<RemoteClient>) {
        let (target, code) = self.link(DeviceKind::Desktop);
        let req = recur_remote::PairRequest {
            code,
            name: "Laptop".into(),
            kind: "desktop".into(),
        };
        let token = recur_remote::pair(&target, &req).await.unwrap().token;
        let handle = tokio::runtime::Handle::current();
        let client = RemoteClient::connect(&handle, target.clone(), token);
        client.connected().await.unwrap();
        (target, client)
    }

    async fn raw(&self) -> (Endpoint, Raw) {
        let (ep, conn) = self.dial(ALPN_WS).await;
        let (send, recv) = conn.open_bi().await.unwrap();
        let io: Box<dyn Io> = Box::new(tokio::io::join(recv, send));
        let ws = WebSocketStream::from_raw_socket(io, Role::Client, None).await;
        (ep, Raw(ws))
    }
}

#[tokio::test]
async fn a_phone_pairs_and_calls_over_iroh() {
    let host = host().await;
    let wrong = host
        .pair(json!({ "code": "AAAA-AAAA", "name": "Phone", "kind": "phone" }))
        .await;
    assert!(
        wrong["error"]
            .as_str()
            .unwrap()
            .contains("wrong or expired")
    );
    let token = host.phone().await;
    let (_ep, mut raw) = host.raw().await;
    let welcome = raw.hello(&token, "c", Value::Null).await;
    assert_eq!(welcome["type"], "welcome", "{welcome}");
    assert_eq!(welcome["scope"], "phone");
    let f = raw.call(1, "phone.home", json!({})).await;
    assert!(f["error"].is_null(), "{f}");
    let f = raw.call(2, "projects.list_projects", json!({})).await;
    assert_eq!(f["error"]["code"], "denied", "{f}");
}

#[tokio::test]
async fn a_revoked_phone_is_refused_over_iroh() {
    let host = host().await;
    let token = host.phone().await;
    let (_ep, mut live) = host.raw().await;
    assert_eq!(
        live.hello(&token, "a", Value::Null).await["type"],
        "welcome"
    );
    let id = host.devices.list()[0].id.clone();
    assert!(host.devices.revoke(&id).unwrap());
    let refused = live.expect("refused").await;
    assert!(refused["message"].as_str().unwrap().contains("revoked"));
    let (_ep, mut again) = host.raw().await;
    let f = again.hello(&token, "b", Value::Null).await;
    assert_eq!(f["type"], "refused", "{f}");
}

#[tokio::test]
async fn the_node_is_the_same_after_a_restart() {
    let host = host().await;
    let first = host.server.p2p().unwrap().id;
    host.server.stop().await;
    let devices = Arc::new(Devices::open(host.dir.path()).unwrap());
    let again = serve(&host.dir, &devices, &host.relay).await;
    assert_eq!(again.p2p().unwrap().id, first);
    again.stop().await;
}

#[tokio::test]
async fn a_desktop_pairs_and_calls_over_iroh() {
    let host = host().await;
    let (target, code) = host.link(DeviceKind::Phone);
    let req = recur_remote::PairRequest {
        code,
        name: "Laptop".into(),
        kind: "desktop".into(),
    };
    let e = recur_remote::pair(&target, &req).await.unwrap_err();
    assert!(e.message.contains("Pair a desktop"), "{e}");
    let (_, client) = host.desktop().await;
    assert_eq!(host.devices.list()[0].kind, DeviceKind::Desktop);
    client.services().inbox.get_inbox().await.unwrap();
}

#[tokio::test]
async fn a_desktop_reconnects_over_iroh_after_the_host_restarts() {
    let mut host = host().await;
    let (_, client) = host.desktop().await;
    host.server.stop().await;
    let offline = || matches!(client.status().borrow().state, ConnState::Offline(_));
    until("offline", offline).await;
    host.server = serve(&host.dir, &host.devices, &host.relay).await;
    client.retry_now();
    let connected = || client.status().borrow().state == ConnState::Connected;
    until("connected again", connected).await;
    client.services().inbox.get_inbox().await.unwrap();
}

#[tokio::test]
async fn a_revoked_desktop_is_refused_over_iroh() {
    let host = host().await;
    let (target, client) = host.desktop().await;
    let id = host.devices.list()[0].id.clone();
    assert!(host.devices.revoke(&id).unwrap());
    let refused = || matches!(client.status().borrow().state, ConnState::Refused(_));
    until("refused", refused).await;
    let token = "not-a-token".to_owned();
    let again = RemoteClient::connect(&tokio::runtime::Handle::current(), target, token);
    assert!(again.connected().await.is_err());
}

/// Whether two native endpoints on one machine leave the relay for a direct path. Not every
/// test machine lets them, so it only says what it saw.
#[tokio::test]
async fn a_native_client_may_go_direct() {
    let host = host().await;
    let ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(host.url().into()))
        .bind()
        .await
        .unwrap();
    let conn = ep.connect(host.addr(), ALPN_WS).await.unwrap();
    let (send, recv) = conn.open_bi().await.unwrap();
    let io: Box<dyn Io> = Box::new(tokio::io::join(recv, send));
    let mut raw = Raw(WebSocketStream::from_raw_socket(io, Role::Client, None).await);
    let token = host.phone().await;
    assert_eq!(raw.hello(&token, "c", Value::Null).await["type"], "welcome");
    let end = Instant::now() + Duration::from_secs(5);
    let direct = loop {
        let selected_ip = conn.paths().iter().any(|p| p.is_selected() && p.is_ip());
        if selected_ip || Instant::now() > end {
            break selected_ip;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    eprintln!("direct path: {direct}");
}

#[tokio::test]
async fn a_relay_with_a_login_admits_only_who_has_it() {
    let host = host_with(Some("paid")).await;
    let stranger = host.browser(false).await;
    let tried = tokio::time::timeout(
        Duration::from_secs(3),
        stranger.connect(host.addr(), ALPN_PAIR),
    );
    assert!(
        !matches!(tried.await, Ok(Ok(_))),
        "a client without the login got through"
    );
    assert!(
        host.denied.load(Ordering::SeqCst) > 0,
        "the relay never saw it"
    );
    let token = host.phone().await;
    let (_ep, mut raw) = host.raw().await;
    assert_eq!(raw.hello(&token, "p", Value::Null).await["type"], "welcome");
    let (target, client) = host.desktop().await;
    assert!(matches!(&target, Target::Iroh { relay, .. } if relay.token() == Some("paid")));
    client.services().inbox.get_inbox().await.unwrap();
}
