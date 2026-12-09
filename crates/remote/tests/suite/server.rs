//! What the host accepts and from whom.

use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use recur_remote::{
    ConnState, DeviceKind, Devices, Limits, Options, PairRequest, PassThrough, RemoteClient,
    Server, pair,
};
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::support::{Host, Raw, bind, until};

fn fake() -> Services {
    Fake::fresh(Overrides::default()).services()
}

async fn http(
    host: &Host,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Value) {
    let tcp = TcpStream::connect(host.addr).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host.addr.to_string());
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = send
        .send_request(
            req.body(Full::new(bytes::Bytes::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn code(code: &str) -> Value {
    json!({ "code": code, "name": "Laptop", "kind": "desktop" })
}

#[tokio::test]
async fn health_says_only_product_and_protocol() {
    let host = Host::start(fake()).await;
    let (status, body) = http(&host, "GET", "/health", &[], Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "product": "recur", "protocol": 1 }));
}

#[tokio::test]
async fn other_listen_addresses_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let services = fake();
    let started = Server::start(
        services.clone(),
        Arc::new(Devices::open(dir.path()).unwrap()),
        Arc::new(PassThrough(services)),
        Options {
            listen: Some("0.0.0.0:0".parse().unwrap()),
            router: None,
            agents: None,
            relay: None,
            allow_unencrypted: false,
            name: "host".into(),
            app: String::new(),
            data_dir: dir.path().to_owned(),
            limits: Limits::default(),
        },
    )
    .await;
    let e = started.err().expect("refused").to_string();
    assert!(e.contains("not be encrypted"), "{e}");
}

#[tokio::test]
async fn nothing_is_answered_before_hello() {
    let host = Host::start(fake()).await;
    let mut raw = host.raw().await;
    raw.send(json!({ "type": "call", "id": 1, "method": "workspaces.list_workspaces" }))
        .await;
    assert_eq!(raw.next().await.unwrap()["type"], "refused");
    assert_eq!(raw.next().await, None);
}

#[tokio::test]
async fn a_large_first_frame_is_refused_unread() {
    use tokio::io::AsyncWriteExt as _;
    let host = Host::start(fake()).await;
    let mut raw = host.raw().await;
    // A masked text frame of 8 MB, of which only the header and a little comes.
    let mut frame = vec![0x81, 0xff];
    frame.extend((8u64 << 20).to_be_bytes());
    frame.extend([0; 4 + 1024]);
    raw.0.get_mut().write_all(&frame).await.unwrap();
    let closed = async { while raw.next().await.is_some() {} };
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("refused before the hello timeout");
}

#[tokio::test]
async fn a_connection_that_reads_no_answers_is_dropped() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let limits = Limits {
        idle: Duration::from_secs(1),
        ..Limits::default()
    };
    let host = Host::with(fake(), limits, None).await;
    let mut tcp = TcpStream::connect(host.addr).await.unwrap();
    let ask = "GET /health HTTP/1.1\r\nhost: x\r\n\r\n".repeat(1000);
    // Until the host stops reading because its answers are not read.
    while let Ok(r) =
        tokio::time::timeout(Duration::from_millis(500), tcp.write_all(ask.as_bytes())).await
    {
        if r.is_err() {
            break;
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let closed = async {
        let mut buf = vec![0; 1 << 20];
        while matches!(tcp.read(&mut buf).await, Ok(n) if n > 0) {}
    };
    tokio::time::timeout(Duration::from_secs(3), closed)
        .await
        .expect("closed by the host");
}

/// Another user of the host can take its port while it is down, and clients reconnect by
/// themselves.
#[tokio::test]
async fn what_took_the_hosts_port_learns_no_token() {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    let mut host = Host::start(fake()).await;
    let client = host.client(DeviceKind::Desktop).await;
    let stored = std::fs::read_to_string(host.dir.path().join("remote.json")).unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    host.stop().await;
    let squatter = bind(host.addr).await;
    let (tcp, _) = squatter.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let said = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["type"], "prove");
    assert_ne!(said["key"], stored["devices"][0]["tokenHash"]);
    for reply in [
        json!({ "type": "proof", "proof": "0".repeat(64), "nonce": "n" }),
        json!({ "type": "welcome", "protocol": 1, "app": "1", "machine": "m", "name": "h",
            "scope": "desktop", "epoch": "e", "seq": 0, "resumed": false }),
    ] {
        let _ = ws.send(Message::text(reply.to_string())).await;
    }
    let more = ws.next().await;
    assert!(!matches!(more, Some(Ok(Message::Text(_)))), "{more:?}");
    until("offline", || {
        matches!(&client.status().borrow().state, ConnState::Offline(e) if e.contains("not the host"))
    })
    .await;
}

#[tokio::test]
async fn a_proof_is_for_one_connection() {
    let host = Host::start(fake()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let mut raw = host.raw().await;
    let stored = std::fs::read_to_string(host.dir.path().join("remote.json")).unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    let hash = stored["devices"][0]["tokenHash"].as_str().unwrap();
    use sha2::Digest as _;
    let key = recur_base::hex(sha2::Sha256::digest(hash.as_bytes()));
    let prove = json!({ "type": "prove", "key": key, "nonce": "a" });
    raw.send(prove.clone()).await;
    let p = raw.expect("proof").await;
    let theirs = p["nonce"].as_str().unwrap();
    assert_eq!(p["proof"], recur_remote::proof(hash, "a", theirs));
    let mine = recur_remote::seal(&token, "a", theirs);
    assert_eq!(raw.hello(&mine, "c", Value::Null).await["type"], "welcome");

    // What the host stores does not stand in for the token.
    let from_hash = recur_remote::seal(hash, "a", theirs);
    let proof = p["proof"].as_str().unwrap();
    for wrong in [mine.as_str(), &token, proof, &from_hash, hash, ""] {
        let mut raw = host.raw().await;
        raw.send(prove.clone()).await;
        raw.expect("proof").await;
        assert_eq!(raw.hello(wrong, "c", Value::Null).await["type"], "refused");
        let mut raw = host.raw().await;
        if wrong != token {
            assert_eq!(raw.hello(wrong, "c", Value::Null).await["type"], "refused");
        }
    }
}

#[tokio::test]
async fn a_bad_token_is_refused_for_good() {
    let host = Host::start(fake()).await;
    let client = RemoteClient::connect(
        &tokio::runtime::Handle::current(),
        host.target(),
        "nope".into(),
    );
    let e = client.connected().await.unwrap_err();
    assert!(e.message.contains("not paired"), "{e}");
    assert!(matches!(
        client.status().borrow().state,
        ConnState::Refused(_)
    ));
    let e = client.services().inbox.get_inbox().await.unwrap_err();
    assert!(e.message.contains("not paired"), "{e}");
}

#[tokio::test]
async fn a_protocol_mismatch_says_which_side_to_update() {
    let host = Host::start(fake()).await;
    for (protocol, side) in [(0, "this device (it is 9.9)"), (2, "host (it is 1.2.3)")] {
        let mut raw = host.raw().await;
        raw.send(json!({
            "type": "hello", "protocol": protocol, "app": "9.9", "token": "x", "client": "c",
        }))
        .await;
        let f = raw.next().await.unwrap();
        assert_eq!(
            (&f["type"], &f["retry"]),
            (&json!("refused"), &json!(false))
        );
        assert!(f["message"].as_str().unwrap().contains(side), "{f}");
    }
}

#[tokio::test]
async fn failed_attempts_lock_the_address_out() {
    let limits = Limits {
        failures: 3,
        ..Limits::default()
    };
    let host = Host::with(fake(), limits, None).await;
    let token = host.token(DeviceKind::Desktop).await;
    for _ in 0..2 {
        let (status, _) = http(&host, "POST", "/pair", &[], code("AAAA-AAAA")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let f = host.raw().await.hello("nope", "c", Value::Null).await;
    assert_eq!(f["type"], "refused");
    let good = host.devices.new_code(DeviceKind::Desktop).unwrap();
    let (status, _) = http(&host, "POST", "/pair", &[], code(&good)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // Everyone behind ssh or a local proxy shares an address: a paired device still gets in.
    let f = host.raw().await.hello("nope", "c", Value::Null).await;
    assert_eq!((&f["type"], &f["retry"]), (&json!("refused"), &json!(true)));
    let f = host.raw().await.hello(&token, "c", Value::Null).await;
    assert_eq!(f["type"], "welcome");
}

#[tokio::test]
async fn browsers_connect_only_from_the_hosts_own_page() {
    let host = Host::start(fake()).await;
    let own = format!("http://{}", host.addr);
    for (origin, want) in [
        ("https://evil.example", StatusCode::FORBIDDEN),
        ("null", StatusCode::FORBIDDEN),
        (own.as_str(), StatusCode::SWITCHING_PROTOCOLS),
    ] {
        let headers = [
            ("origin", origin),
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ];
        let tcp = TcpStream::connect(host.addr).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(conn.with_upgrades());
        let mut req = Request::get("/ws").header("host", host.addr.to_string());
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let res = send
            .send_request(req.body(Full::new(bytes::Bytes::new())).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), want, "{origin}");
        if want == StatusCode::SWITCHING_PROTOCOLS {
            assert_eq!(
                res.headers()["sec-websocket-accept"],
                "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
            );
        }
    }
    let good = host.devices.new_code(DeviceKind::Desktop).unwrap();
    let evil = [("origin", "https://evil.example")];
    let (status, _) = http(&host, "POST", "/pair", &evil, code(&good)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = http(&host, "POST", "/pair", &[], code(&good)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the refused request left the code unused"
    );
}

#[tokio::test]
async fn pairing_refuses_what_it_cannot_read() {
    let host = Host::start(fake()).await;
    let (status, _) = http(&host, "POST", "/pair", &[], json!({ "code": "x" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let big = json!({ "code": "x".repeat(10_000), "name": "n", "kind": "desktop" });
    let (status, _) = http(&host, "POST", "/pair", &[], big).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let phone = host.devices.new_code(DeviceKind::Phone).unwrap();
    let req = PairRequest {
        code: phone,
        name: "Laptop".into(),
        kind: "desktop".into(),
    };
    let e = pair(&host.target(), &req).await.unwrap_err();
    assert!(e.message.contains("phone only"), "{e}");
}

#[tokio::test]
async fn revoking_closes_the_live_connection() {
    let host = Host::start(fake()).await;
    let client = host.client(DeviceKind::Desktop).await;
    let other = host.client(DeviceKind::Desktop).await;
    let id = host.devices.list()[0].id.clone();
    assert!(host.devices.revoke(&id).unwrap());
    until("refused", || {
        matches!(client.status().borrow().state, ConnState::Refused(_))
    })
    .await;
    assert!(client.services().inbox.get_inbox().await.is_err());
    other.services().inbox.get_inbox().await.unwrap();
}

#[tokio::test]
async fn unknown_methods_and_bad_arguments_are_errors() {
    let host = Host::start(fake()).await;
    let token = host.token(DeviceKind::Desktop).await;
    let mut raw = host.raw().await;
    assert_eq!(raw.hello(&token, "c", Value::Null).await["type"], "welcome");
    for (id, method, want) in [
        (1, "workspaces.nope", "unknownMethod"),
        (2, "nope", "unknownMethod"),
        (3, "workspaces.get_workspace", "badArgs"),
        (4, "shell.get_shell_state", "denied"),
        (5, "settings.clear_all_data", "denied"),
        (6, "code.bridge_ping", "denied"),
    ] {
        let f = raw.call(id, method, json!({ "n": 1, "id": 7 })).await;
        assert_eq!(f["error"]["code"], want, "{method}: {f}");
    }
    // A frame the host does not know ends the connection.
    raw.send(json!({ "type": "what" })).await;
    assert_eq!(raw.next().await, None);
}

#[tokio::test]
async fn events_reach_only_the_devices_that_may_have_them() {
    let host = Host::start(fake()).await;
    let mut desktop = host.raw().await;
    let token = host.token(DeviceKind::Desktop).await;
    desktop.hello(&token, "d", Value::Null).await;
    let mut phone = host.raw().await;
    let token = host.token(DeviceKind::Phone).await;
    phone.hello(&token, "p", Value::Null).await;
    host.services.emit(AppEvent::AppReady);
    host.services.emit(AppEvent::SettingsUpdated);
    host.services.emit(AppEvent::SystemTheme(true));
    host.services
        .emit(AppEvent::BriefingUpdated(Default::default()));
    assert_eq!(desktop.expect("event").await["name"], "settings.updated");
    assert_eq!(desktop.expect("event").await["name"], "briefing.updated");
    assert_eq!(phone.expect("event").await["name"], "briefing.updated");
}

#[tokio::test]
async fn uploads_land_in_the_hosts_storage() {
    let limits = Limits {
        upload_bytes: 1 << 20,
        ..Limits::default()
    };
    let host = Host::with(fake(), limits, None).await;
    let client = host.client(DeviceKind::Desktop).await;
    let bytes: Vec<u8> = (0..700_000u32).map(|i| i as u8).collect();
    let path = client.upload("../../evil/shot.png", &bytes).await.unwrap();
    let root = host.dir.path().join("uploads");
    assert!(std::path::Path::new(&path).starts_with(&root), "{path}");
    assert!(path.ends_with("/shot.png"));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let empty = client.upload("empty", &[]).await.unwrap();
    assert_eq!(std::fs::read(empty).unwrap(), b"");
    let e = client.upload("big", &vec![0; 2 << 20]).await.unwrap_err();
    assert!(e.message.contains("larger than"), "{e}");
    let phone = host.client(DeviceKind::Phone).await;
    let e = phone.upload("x", b"x").await.unwrap_err();
    assert!(e.message.contains("may not call upload"), "{e}");
}

#[tokio::test]
async fn assets_arrive_in_pieces_with_their_own_errors() {
    use recur_services::api::{Asset, AssetError};
    let body: Vec<u8> = (0..1_500_000u32).map(|i| (i * 7) as u8).collect();
    let big = Asset {
        content_type: "image/png".into(),
        cache_control: "no-store".into(),
        body,
    };
    let answer = big.clone();
    let overrides = Overrides::default().fetch_asset(move |_, url| match url.as_str() {
        "/big" => Ok(answer.clone()),
        _ => Err(AssetError::new(403, "no")),
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let client = host.client(DeviceKind::Desktop).await;
    let assets = client.services().assets;
    assert_eq!(assets.fetch_asset("/big").await.unwrap(), big);
    assert_eq!(
        assets.fetch_asset("/other").await,
        Err(AssetError::new(403, "no"))
    );
    client.close();
    until("closed", || {
        client.status().borrow().state == ConnState::Closed
    })
    .await;
    assert_eq!(assets.fetch_asset("/big").await.unwrap_err().status, 503);
}

#[tokio::test]
async fn an_idle_connection_is_dropped() {
    let limits = Limits {
        ping: Duration::from_millis(100),
        idle: Duration::from_secs(1),
        ..Limits::default()
    };
    let host = Host::with(fake(), limits, None).await;
    let token = host.token(DeviceKind::Desktop).await;
    let mut raw = host.raw().await;
    raw.hello(&token, "c", Value::Null).await;
    // Reading answers pings, so it stays.
    for _ in 0..15 {
        assert_eq!(raw.next().await.unwrap()["type"], "tick");
    }
    // Not reading answers none.
    until("dropped", || {
        host.server.as_ref().unwrap().connections() == 0
    })
    .await;
    let _ = Raw::open(host.addr).await;
}
