use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use http_body_util::Empty;
use parking_lot::Mutex;
use recur_agent::Route;
use recur_agent::testing::{FAKE_STAND_IN, FakeLogin};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Notify;

use super::*;

const HOST: &str = "api.example.test";
const ROUTES: &[Route] = &[
    Route::signed("POST", HOST, "/v1/messages"),
    Route::signed("GET", HOST, "/ws"),
    Route::signed("POST", HOST, "/zen/*"),
    Route::open("GET", HOST, "/catalog"),
    Route::answer("POST", HOST, "/exchange", r#"{"accessToken":"standin"}"#),
];

/// What the fake model host saw: the method, path and query, and the headers.
type Seen = Arc<Mutex<Vec<(String, String, HeaderMap)>>>;

struct Upstream {
    addr: SocketAddr,
    seen: Seen,
    /// Refuses `real-token-1` with 401.
    stale: Arc<AtomicBool>,
    /// Holds the second event of a stream until notified.
    more: Arc<Notify>,
}

/// A model host: `/v1/messages` streams two events, `/ws` echoes after a 101.
async fn upstream() -> Upstream {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (seen, stale, more) = (Seen::default(), Arc::default(), Arc::new(Notify::new()));
    let up = Upstream {
        addr,
        seen: Arc::clone(&seen),
        stale: Arc::clone(&stale),
        more: Arc::clone(&more),
    };
    tokio::spawn(async move {
        loop {
            let (tcp, _) = l.accept().await.unwrap();
            let (seen, stale, more) = (seen.clone(), stale.clone(), more.clone());
            let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                let (seen, stale, more) = (seen.clone(), stale.clone(), more.clone());
                async move {
                    let pq = req.uri().path_and_query().unwrap().to_string();
                    seen.lock()
                        .push((req.method().to_string(), pq, req.headers().clone()));
                    let auth = req.headers().get("authorization").cloned();
                    if stale.load(Ordering::Relaxed)
                        && auth.as_ref().is_some_and(|a| a == "Bearer real-token-1")
                    {
                        let body = Full::new(Bytes::from_static(b"stale")).map_err(|e| match e {});
                        let mut r = Response::new(UnsyncBoxBody::new(body));
                        *r.status_mut() = StatusCode::UNAUTHORIZED;
                        return Ok::<_, Infallible>(r);
                    }
                    if req.uri().path() == "/ws" {
                        let up = hyper::upgrade::on(&mut req);
                        tokio::spawn(async move {
                            let mut io = TokioIo::new(up.await.unwrap());
                            let mut b = [0; 4];
                            io.read_exact(&mut b).await.unwrap();
                            io.write_all(&b).await.unwrap();
                        });
                        let r = Response::builder()
                            .status(101)
                            .header("connection", "upgrade")
                            .header("upgrade", "websocket")
                            .body(UnsyncBoxBody::new(
                                Empty::<Bytes>::new().map_err(|e| match e {}),
                            ))
                            .unwrap();
                        return Ok(r);
                    }
                    let events = futures::stream::unfold(0, move |n| {
                        let more = more.clone();
                        async move {
                            match n {
                                0 => {
                                    Some((Ok(Frame::data(Bytes::from_static(b"event: a\n\n"))), 1))
                                }
                                1 => {
                                    more.notified().await;
                                    Some((Ok(Frame::data(Bytes::from_static(b"event: b\n\n"))), 2))
                                }
                                _ => None,
                            }
                        }
                    });
                    let r = Response::builder()
                        .header("content-type", "text/event-stream")
                        .header("anthropic-ratelimit-unified-status", "allowed")
                        .body(UnsyncBoxBody::new(StreamBody::new(events)))
                        .unwrap();
                    Ok(r)
                }
            });
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });
    up
}

struct Setup {
    proxy: Arc<ModelProxy>,
    login: Arc<FakeLogin>,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    setup_with(Vec::new()).await
}

/// A proxy with the fake login and, for a box it lends to, `more` after it.
async fn setup_with(more: Vec<Arc<dyn ModelLogin>>) -> Setup {
    let up = upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let mut login = FakeLogin::new("fake");
    login.routes = ROUTES.to_vec();
    let login = Arc::new(login);
    let l = Arc::clone(&login);
    let logins: Logins = Arc::new(move |lend| {
        let mut all = vec![Arc::clone(&l) as Arc<dyn ModelLogin>];
        if lend {
            all.extend(more.iter().cloned());
        }
        all
    });
    let proxy = ModelProxy::open(dir.path(), logins).unwrap();
    proxy.set_upstream(&format!("http://{}", up.addr));
    Setup {
        proxy,
        login,
        up,
        _dir: dir,
    }
}

type Sender = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

/// A box's CLI connected through the tunnel, trusting the Manager's CA, to `sni`.
async fn connect(proxy: &Arc<ModelProxy>, sni: &str) -> std::io::Result<Sender> {
    connect_lent(proxy, sni, true).await
}

async fn connect_lent(proxy: &Arc<ModelProxy>, sni: &str, lend: bool) -> std::io::Result<Sender> {
    let (near, far) = tokio::io::duplex(1 << 16);
    let p = Arc::clone(proxy);
    tokio::spawn(async move { p.serve(far, lend).await });
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(proxy.ca_pem().as_bytes()).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(sni.to_owned()).unwrap(), near)
        .await?;
    let (send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(std::io::Error::other)?;
    tokio::spawn(conn.with_upgrades());
    Ok(send)
}

fn request(method: &str, path: &str, bearer: &str) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
        .header("authorization", format!("Bearer {bearer}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .body(Full::new(Bytes::from_static(b"{\"model\":\"haiku\"}")))
        .unwrap()
}

async fn status(s: &Setup, req: Request<Full<Bytes>>) -> u16 {
    let mut send = connect(&s.proxy, HOST).await.unwrap();
    send.send_request(req).await.unwrap().status().as_u16()
}

/// Everything the proxy logs while `f` runs, on this thread's runtime.
async fn logged<F: std::future::Future<Output = ()>>(f: F) -> String {
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let w = buf.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || w.clone())
        .finish();
    let _on = tracing::subscriber::set_default(sub);
    f.await;
    String::from_utf8(buf.0.lock().clone()).unwrap()
}

#[tokio::test]
async fn a_request_goes_on_with_the_real_credential_and_streams_back() {
    let s = setup().await;
    let log = logged(async {
        let mut send = connect(&s.proxy, HOST).await.unwrap();
        let res = send
            .send_request(request("POST", "/v1/messages?beta=true", FAKE_STAND_IN))
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.headers()["anthropic-ratelimit-unified-status"],
            "allowed"
        );
        let mut body = res.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(&first[..], b"event: a\n\n", "before the host finished");
        s.up.more.notify_one();
        let rest = body.collect().await.unwrap().to_bytes();
        assert_eq!(&rest[..], b"event: b\n\n");
    })
    .await;
    let seen = s.up.seen.lock().clone();
    let (method, pq, headers) = &seen[0];
    assert_eq!(
        (method.as_str(), pq.as_str()),
        ("POST", "/v1/messages?beta=true")
    );
    assert_eq!(headers["authorization"], "Bearer real-token-1");
    assert_eq!(headers["anthropic-beta"], "oauth-2025-04-20");
    assert!(
        log.contains("POST api.example.test/v1/messages: 200"),
        "{log}"
    );
    assert!(
        !log.contains("real-token") && !log.contains(FAKE_STAND_IN),
        "{log}"
    );
}

#[tokio::test]
async fn what_no_route_admits_is_refused_and_never_sent() {
    let s = setup().await;
    let log = logged(async {
        let refresh = request("POST", "/v1/oauth/token", FAKE_STAND_IN);
        assert_eq!(status(&s, refresh).await, 403);
        assert_eq!(
            status(&s, request("GET", "/v1/messages", FAKE_STAND_IN)).await,
            403
        );
        assert_eq!(
            status(&s, request("POST", "/v1/messages", "real-token-1")).await,
            403
        );
        let mut other = request("POST", "/v1/messages", FAKE_STAND_IN);
        other
            .headers_mut()
            .insert("host", HeaderValue::from_static("evil.test"));
        assert_eq!(status(&s, other).await, 403);
        assert!(
            connect(&s.proxy, "evil.test").await.is_err(),
            "no certificate"
        );
    })
    .await;
    assert!(s.up.seen.lock().is_empty());
    assert!(
        log.contains("refused POST api.example.test/v1/oauth/token: not allowed"),
        "{log}"
    );
    assert!(
        log.contains("not the stand-in") && log.contains("another host"),
        "{log}"
    );
    assert!(log.contains("refused a connection to evil.test"), "{log}");
    assert!(
        !log.contains("real-token") && !log.contains(FAKE_STAND_IN),
        "{log}"
    );
}

#[tokio::test]
async fn a_refused_credential_is_refreshed_once() {
    let s = setup().await;
    s.up.stale.store(true, Ordering::Relaxed);
    s.up.more.notify_one();
    assert_eq!(
        status(&s, request("POST", "/v1/messages", FAKE_STAND_IN)).await,
        200
    );
    assert_eq!(s.login.refreshes.load(Ordering::Relaxed), 1);
    let seen = s.up.seen.lock().clone();
    let auth: Vec<_> = seen
        .iter()
        .map(|(_, _, h)| h["authorization"].clone())
        .collect();
    assert_eq!(auth, ["Bearer real-token-1", "Bearer real-token-2"]);
}

#[tokio::test]
async fn without_a_login_here_the_cli_is_told_what_to_run() {
    let s = setup().await;
    s.login.missing.store(true, Ordering::Relaxed);
    let mut send = connect(&s.proxy, HOST).await.unwrap();
    let res = send
        .send_request(request("POST", "/v1/messages", FAKE_STAND_IN))
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("fake login"));
    assert!(s.up.seen.lock().is_empty());
}

#[tokio::test]
async fn a_websocket_upgrade_goes_through() {
    let s = setup().await;
    let mut send = connect(&s.proxy, HOST).await.unwrap();
    let mut req = request("GET", "/ws", FAKE_STAND_IN);
    *req.body_mut() = Full::new(Bytes::new());
    req.headers_mut()
        .insert("connection", HeaderValue::from_static("upgrade"));
    req.headers_mut()
        .insert("upgrade", HeaderValue::from_static("websocket"));
    let res = send.send_request(req).await.unwrap();
    assert_eq!(res.status(), 101);
    let mut io = TokioIo::new(hyper::upgrade::on(res).await.unwrap());
    io.write_all(b"ping").await.unwrap();
    let mut b = [0; 4];
    io.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"ping");
    let seen = s.up.seen.lock().clone();
    assert_eq!(seen[0].2["authorization"], "Bearer real-token-1");
    assert_eq!(seen[0].2["upgrade"], "websocket");
    assert!(!seen[0].2.contains_key("content-length") || seen[0].2["content-length"] == "0");
}

#[tokio::test]
async fn a_local_answer_comes_from_here_once_the_stand_in_and_body_are_in() {
    let s = setup().await;
    let mut send = connect(&s.proxy, HOST).await.unwrap();
    let res = send
        .send_request(request("POST", "/exchange", FAKE_STAND_IN))
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], br#"{"accessToken":"standin"}"#);
    assert_eq!(
        status(&s, request("POST", "/exchange", "real-token-1")).await,
        403
    );
    s.login.missing.store(true, Ordering::Relaxed);
    assert_eq!(
        status(&s, request("POST", "/exchange", FAKE_STAND_IN)).await,
        403,
        "without a login here nothing is answered"
    );
    assert!(s.up.seen.lock().is_empty(), "never forwarded");
}

#[tokio::test]
async fn an_open_route_goes_without_any_credential() {
    let s = setup().await;
    s.login.missing.store(true, Ordering::Relaxed);
    s.up.more.notify_one();
    let req = request("GET", "/catalog", FAKE_STAND_IN);
    assert_eq!(status(&s, req).await, 200);
    let seen = s.up.seen.lock().clone();
    assert_eq!(seen[0].1, "/catalog");
    assert!(!seen[0].2.contains_key("authorization"), "{:?}", seen[0].2);
}

#[tokio::test]
async fn a_route_below_a_star_is_signed_too() {
    let s = setup().await;
    s.up.more.notify_one();
    let req = request("POST", "/zen/v1/responses", FAKE_STAND_IN);
    assert_eq!(status(&s, req).await, 200);
    assert_eq!(
        s.up.seen.lock()[0].2["authorization"],
        "Bearer real-token-1"
    );
    assert_eq!(
        status(&s, request("POST", "/zenith", FAKE_STAND_IN)).await,
        403
    );
}

#[tokio::test]
async fn two_logins_of_one_route_are_told_apart_by_their_stand_ins() {
    let mut other = FakeLogin::new("other");
    other.routes = ROUTES.to_vec();
    other.stand_in = "other-standin".into();
    *other.token.lock() = "other-real".into();
    let s = setup_with(vec![Arc::new(other)]).await;
    s.up.more.notify_one();
    let req = request("POST", "/v1/messages", "other-standin");
    assert_eq!(status(&s, req).await, 200);
    assert_eq!(s.up.seen.lock()[0].2["authorization"], "Bearer other-real");
    s.login.missing.store(true, Ordering::Relaxed);
    s.up.more.notify_one();
    let req = request("POST", "/v1/messages", "other-standin");
    assert_eq!(
        status(&s, req).await,
        200,
        "one without a login is passed over"
    );
    assert_eq!(
        status(&s, request("POST", "/v1/messages", FAKE_STAND_IN)).await,
        403,
        "but its own requests are refused"
    );
}

#[test]
fn the_ca_is_made_once_and_its_key_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let a = Ca::open(dir.path()).unwrap();
    let b = Ca::open(dir.path()).unwrap();
    assert_eq!(a.pem, b.pem);
    let mode = std::fs::metadata(dir.path().join("ca.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(
        a.leaf(HOST, &rustls::crypto::aws_lc_rs::default_provider())
            .is_some()
    );
}

#[tokio::test]
async fn a_lent_route_is_signed_whatever_the_box_sends() {
    const GIT: &str = "git.example.test";
    let mut lent = FakeLogin::new("git");
    lent.routes = vec![Route::lent("*", GIT, "/*")];
    let lent = Arc::new(lent);
    let s = setup_with(vec![Arc::clone(&lent) as Arc<dyn ModelLogin>]).await;
    let send = |method: &str, auth: Option<&str>| {
        let mut b = Request::builder()
            .method(method)
            .uri("/o/r.git/git-receive-pack")
            .header("host", GIT);
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Full::new(Bytes::new())).unwrap()
    };
    let status = async |req| {
        let mut c = connect(&s.proxy, GIT).await.unwrap();
        c.send_request(req).await.unwrap().status().as_u16()
    };
    assert_eq!(status(send("POST", None)).await, 200);
    assert_eq!(status(send("PATCH", Some("token gho_mine"))).await, 200);
    lent.missing.store(true, Ordering::Relaxed);
    assert_eq!(status(send("GET", None)).await, 200, "goes as it is");
    let seen = s.up.seen.lock().clone();
    let auth: Vec<_> = seen
        .iter()
        .map(|(m, _, h)| (m.as_str(), h.get("authorization").cloned()))
        .collect();
    assert_eq!(
        auth,
        [
            (
                "POST",
                Some(HeaderValue::from_static("Bearer real-token-1"))
            ),
            (
                "PATCH",
                Some(HeaderValue::from_static("Bearer real-token-1"))
            ),
            ("GET", None),
        ]
    );
    // A box whose network leaves the host out is lent nothing there.
    assert!(connect_lent(&s.proxy, GIT, false).await.is_err());
    assert_eq!(s.up.seen.lock().len(), 3);
}
