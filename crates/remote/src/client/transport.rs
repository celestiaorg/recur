//! Reaching a host: through the system `ssh`, or straight to a loopback or tailnet address, over
//! TLS, or over iroh to its NodeId.

use std::fmt;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use parking_lot::Mutex;
use recur_phone_link::{ALPN_PAIR, ALPN_RUNNER, ALPN_WS};
use recur_services::{Error, Result};
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

use crate::listen::{DEFAULT_PORT, private};
use crate::protocol::{PairReply, PairRequest};
use crate::server::Relay;

const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
/// A host's frames: pieces and events, with room for a large event.
const MAX_HOST_FRAME: usize = 64 * 1024 * 1024;
const MAX_STDERR: u64 = 4096;

pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

pub(crate) type Ws = WebSocketStream<Box<dyn Io>>;

/// Where a sandbox is while it runs, and the token it knows.
pub(crate) type Aim = Option<(Target, String)>;

/// Where a connection comes from.
pub(crate) enum Dial {
    To(Target),
    /// The machine opens it.
    From(Arc<Incoming>),
    /// A sandbox's, while it runs: nothing is dialed of one that does not.
    When(watch::Receiver<Aim>),
}

impl fmt::Display for Dial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::To(t) => t.fmt(f),
            Self::From(_) => f.write_str("the machine"),
            Self::When(_) => f.write_str("the sandbox"),
        }
    }
}

/// The connections one machine opens: the newest wins.
#[derive(Default)]
pub(crate) struct Incoming {
    slot: Mutex<Option<Accepted>>,
    hung_up: std::sync::atomic::AtomicBool,
    came: tokio::sync::Notify,
}

/// A connection, and what says that it is over.
pub(super) type Accepted = (Ws, DropGuard);

impl Incoming {
    /// The token is cancelled when the connection is over.
    pub fn put(&self, ws: Ws) -> CancellationToken {
        let over = CancellationToken::new();
        *self.slot.lock() = Some((ws, over.clone().drop_guard()));
        self.came.notify_waiters();
        over
    }

    pub fn hang_up(&self) {
        self.hung_up
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.came.notify_waiters();
    }

    pub(super) async fn next(&self) -> Accepted {
        loop {
            let came = self.came.notified();
            if let Some(ws) = self.slot.lock().take() {
                self.hung_up
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                return ws;
            }
            came.await;
        }
    }

    /// Returns when a newer connection waits, or this one is to end.
    pub(super) async fn replaced(&self) {
        loop {
            let came = self.came.notified();
            if self.slot.lock().is_some() || self.hung_up.load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            came.await;
        }
    }
}

/// Where a host is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `ssh://[user@]host[:port][?port=N]`: `port` is the host's own listener, on its loopback.
    Ssh {
        user: Option<String>,
        host: String,
        ssh_port: Option<u16>,
        port: u16,
    },
    /// `ws://host[:port]`, to a loopback or tailnet address.
    Ws { host: String, port: u16 },
    /// `wss://host[:port]`.
    Wss { host: String, port: u16 },
    /// `iroh://<NodeId>[?relay=URL[&token=T]]`: the relay when the host uses its own, and its
    /// login.
    Iroh { node: EndpointId, relay: Relay },
}

impl Target {
    pub fn parse(s: &str) -> Result<Self> {
        let bad = |why: &str| Error::new(format!("{s}: {why}"));
        let url = Url::parse(s).map_err(|e| bad(&e.to_string()))?;
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| bad("no host"))?
            .trim_matches(['[', ']'])
            .to_owned();
        match url.scheme() {
            "ssh" => {
                let user = Some(url.username()).filter(|u| !u.is_empty());
                // Neither may read as an ssh option.
                if host.starts_with('-') || user.is_some_and(|u| u.starts_with('-')) {
                    return Err(bad("bad host or user name"));
                }
                let port = match url.query_pairs().find(|(k, _)| k == "port") {
                    Some((_, p)) => p.parse().map_err(|_| bad("bad port"))?,
                    None => DEFAULT_PORT,
                };
                Ok(Self::Ssh {
                    user: user.map(str::to_owned),
                    host,
                    ssh_port: url.port(),
                    port,
                })
            }
            "ws" => Ok(Self::Ws {
                host,
                port: url.port().unwrap_or(DEFAULT_PORT),
            }),
            "wss" => Ok(Self::Wss {
                host,
                port: url.port().unwrap_or(443),
            }),
            "iroh" => {
                let query = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v);
                let relay = match query("relay") {
                    Some(r) => Relay::At(
                        recur_phone_link::relay_url(&r).map_err(|e| bad(&e))?,
                        query("token").map(|t| t.into_owned()),
                    ),
                    None => Relay::N0,
                };
                Ok(Self::Iroh {
                    node: host.parse().map_err(|_| bad("bad NodeId"))?,
                    relay,
                })
            }
            _ => Err(bad("expected ssh://, ws://, wss:// or iroh://")),
        }
    }

    /// The address `s` without a relay's login, for people to see.
    pub(crate) fn shown(s: &str) -> String {
        let Ok(mut url) = Url::parse(s) else {
            return s.to_owned();
        };
        if !url.query_pairs().any(|(k, _)| k == "token") {
            return s.to_owned();
        }
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != "token")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.query_pairs_mut().clear().extend_pairs(kept);
        url.to_string()
    }

    /// `[user@]host[:port]` of an `ssh://` address.
    pub(crate) fn ssh_name(&self) -> Option<String> {
        let Self::Ssh {
            user,
            host,
            ssh_port,
            ..
        } = self
        else {
            return None;
        };
        let user = user.as_ref().map(|u| format!("{u}@")).unwrap_or_default();
        let port = ssh_port.map(|p| format!(":{p}")).unwrap_or_default();
        Some(format!("{user}{host}{port}"))
    }

    /// The `Host` header.
    fn authority(&self) -> String {
        match self {
            Self::Ssh { port, .. } => format!("127.0.0.1:{port}"),
            Self::Iroh { node, .. } => node.fmt_short().to_string(),
            Self::Ws { host, port } | Self::Wss { host, port } if host.contains(':') => {
                format!("[{host}]:{port}")
            }
            Self::Ws { host, port } | Self::Wss { host, port } => format!("{host}:{port}"),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ssh { host, .. } => write!(f, "{host} over ssh"),
            Self::Iroh { node, .. } => write!(f, "machine {}", node.fmt_short()),
            Self::Ws { .. } | Self::Wss { .. } => f.write_str(&self.authority()),
        }
    }
}

/// What `ssh` said when it failed.
type Stderr = Arc<Mutex<String>>;

struct Opened {
    io: Box<dyn Io>,
    /// Kills `ssh` when the connection is dropped.
    guard: Option<DropGuard>,
    stderr: Stderr,
}

impl Opened {
    fn plain(io: impl Io + 'static) -> Self {
        Self {
            io: Box::new(io),
            guard: None,
            stderr: Stderr::default(),
        }
    }
}

async fn open(target: &Target) -> io::Result<Opened> {
    match target {
        Target::Ssh {
            user,
            host,
            ssh_port,
            port,
        } => ssh(user.as_deref(), host, *ssh_port, *port),
        Target::Ws { host, port } => {
            // Unencrypted, so only where the network is this machine or already encrypted.
            let mut refused = false;
            let mut failed = None;
            for addr in tokio::net::lookup_host((host.as_str(), *port)).await? {
                if !private(addr.ip()) {
                    refused = true;
                    continue;
                }
                match tcp(addr).await {
                    Ok(s) => return Ok(Opened::plain(s)),
                    Err(e) => failed = Some(e),
                }
            }
            Err(failed.unwrap_or_else(|| {
                io::Error::other(if refused {
                    format!(
                        "{host} is not a loopback or tailnet address, and ws:// is not encrypted: use wss:// or ssh://"
                    )
                } else {
                    format!("{host} has no address")
                })
            }))
        }
        Target::Wss { host, port } => {
            let tcp = tcp((host.as_str(), *port)).await?;
            let name = ServerName::try_from(host.clone()).map_err(io::Error::other)?;
            let tls = tokio_rustls::TlsConnector::from(Arc::new(tls_config()?));
            Ok(Opened::plain(tls.connect(name, tcp).await?))
        }
        // Its streams are dialed by what they carry.
        Target::Iroh { .. } => Err(io::Error::other("iroh is not a byte stream")),
    }
}

/// The key this process dials iroh with: [`use_iroh_key`]'s, or one for this run.
static IROH_KEY: OnceLock<SecretKey> = OnceLock::new();
/// An endpoint for each relay that targets name, bound on first use.
static ENDPOINTS: tokio::sync::Mutex<Vec<(Relay, Endpoint)>> =
    tokio::sync::Mutex::const_new(Vec::new());

/// Dials iroh with the key kept in `data_dir`, made there on first use, so this client's NodeId
/// stays the same across restarts. The first data dir of a process is the one it keeps.
pub fn use_iroh_key(data_dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = data_dir.join("iroh-client.key");
    let key = match std::fs::read_to_string(&path) {
        Ok(hex) => crate::devices::unhex32(hex.trim())
            .ok_or_else(|| io::Error::other(format!("{}: not a key", path.display())))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = crate::devices::random_key();
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            std::io::Write::write_all(&mut f, recur_base::hex(key).as_bytes())?;
            key
        }
        Err(e) => return Err(e),
    };
    let _ = IROH_KEY.set(SecretKey::from_bytes(&key));
    Ok(())
}

// simplify: endpoints live as long as the process and are bound on the runtime that first dials;
// a process that drops that runtime and dials again on another needs them per runtime.
async fn endpoint(relay: &Relay) -> io::Result<Endpoint> {
    let mut eps = ENDPOINTS.lock().await;
    eps.retain(|(_, ep)| !ep.is_closed());
    if let Some((_, ep)) = eps.iter().find(|(r, _)| r == relay) {
        return Ok(ep.clone());
    }
    let key = IROH_KEY.get_or_init(|| SecretKey::from_bytes(&crate::devices::random_key()));
    let ep = crate::server::p2p_builder(relay)
        .secret_key(key.clone())
        .bind()
        .await
        .map_err(|e| io::Error::other(format!("iroh endpoint: {e}")))?;
    eps.push((relay.clone(), ep.clone()));
    Ok(ep)
}

/// A stream to the host's `alpn`, directly where the network lets the two meet, through the
/// relay where it does not.
async fn iroh_stream(
    node: EndpointId,
    relay: &Relay,
    alpn: &[u8],
) -> io::Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
    let ep = endpoint(relay).await?;
    let mut to = EndpointAddr::new(node);
    if let Some(r) = relay.url() {
        to = to.with_relay_url(r.clone());
    }
    let conn = tokio::time::timeout(PAIR_TIMEOUT, ep.connect(to, alpn))
        .await
        .map_err(|_| io::Error::other("it did not answer in time"))?
        .map_err(io::Error::other)?;
    // The streams keep the connection open, and dropping them closes it.
    conn.open_bi().await.map_err(io::Error::other)
}

async fn tcp(addr: impl tokio::net::ToSocketAddrs) -> io::Result<TcpStream> {
    let s = TcpStream::connect(addr).await?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// The platform's CA store, as `recur-http` uses it: without one, certificates fail to verify
/// and nothing panics.
fn tls_config() -> io::Result<rustls::ClientConfig> {
    let builder = || {
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)
    };
    Ok(match builder()?.with_platform_verifier() {
        Ok(b) => b.with_no_client_auth(),
        Err(e) => {
            tracing::warn!("remote: no CA store ({e}); wss:// will fail");
            builder()?
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth()
        }
    })
}

fn ssh_args(user: Option<&str>, host: &str, ssh_port: Option<u16>, port: u16) -> Vec<String> {
    let mut args: Vec<String> = [
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=15",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-W",
    ]
    .map(str::to_owned)
    .into();
    args.push(format!("127.0.0.1:{port}"));
    if let Some(p) = ssh_port {
        args.extend(["-p".to_owned(), p.to_string()]);
    }
    if let Some(u) = user {
        args.extend(["-l".to_owned(), u.to_owned()]);
    }
    args.extend(["--".to_owned(), host.to_owned()]);
    args
}

fn ssh(user: Option<&str>, host: &str, ssh_port: Option<u16>, port: u16) -> io::Result<Opened> {
    let mut child = tokio::process::Command::new("ssh")
        .args(ssh_args(user, host, ssh_port, port))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => io::Error::other("there is no ssh on this machine's PATH"),
            _ => e,
        })?;
    let (Some(stdin), Some(stdout), Some(err)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(io::Error::other("ssh has no pipes"));
    };
    let token = CancellationToken::new();
    let stderr = Stderr::default();
    tokio::spawn({
        let (token, stderr) = (token.clone(), Arc::clone(&stderr));
        async move {
            let mut said = String::new();
            let mut err = err.take(MAX_STDERR);
            tokio::select! {
                () = token.cancelled() => {}
                _ = err.read_to_string(&mut said) => {
                    *stderr.lock() = said.trim().to_owned();
                    tokio::select! {
                        () = token.cancelled() => {}
                        _ = child.wait() => {}
                    }
                }
            }
            let _ = child.kill().await;
        }
    });
    Ok(Opened {
        io: Box::new(tokio::io::join(stdout, stdin)),
        guard: Some(token.drop_guard()),
        stderr,
    })
}

/// `ssh`'s own words when it has any: its exit reads as a closed connection here.
async fn explain(target: &Target, stderr: &Stderr, e: impl fmt::Display) -> String {
    if matches!(target, Target::Ssh { .. }) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let said = stderr.lock().clone();
        if !said.is_empty() {
            return said;
        }
    }
    format!("{target}: {e}")
}

/// What a client reads of a host.
pub(crate) fn host_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_HOST_FRAME))
        .max_frame_size(Some(MAX_HOST_FRAME))
}

pub(crate) async fn websocket(
    target: &Target,
    path: &str,
) -> std::result::Result<(Ws, Option<DropGuard>), String> {
    if let Target::Iroh { node, relay } = target {
        // The ALPN says what the path does, and the stream is the WebSocket's from the start.
        let alpn = if path == "/runner" {
            ALPN_RUNNER
        } else {
            ALPN_WS
        };
        let (send, recv) = iroh_stream(*node, relay, alpn)
            .await
            .map_err(|e| format!("{target}: {e}"))?;
        let io: Box<dyn Io> = Box::new(tokio::io::join(recv, send));
        let ws = WebSocketStream::from_raw_socket(io, Role::Client, Some(host_config())).await;
        return Ok((ws, None));
    }
    let opened = open(target).await.map_err(|e| format!("{target}: {e}"))?;
    let config = host_config();
    let url = format!("ws://{}{path}", target.authority());
    match tokio_tungstenite::client_async_with_config(url, opened.io, Some(config)).await {
        Ok((ws, _)) => Ok((ws, opened.guard)),
        Err(e) => Err(explain(target, &opened.stderr, e).await),
    }
}

/// Exchanges a pairing code for this device's token.
pub async fn pair(target: &Target, req: &PairRequest) -> Result<PairReply> {
    tokio::time::timeout(PAIR_TIMEOUT, post_pair(target, req))
        .await
        .unwrap_or_else(|_| Err(Error::new(format!("{target} did not answer in time"))))
}

async fn post_pair(target: &Target, req: &PairRequest) -> Result<PairReply> {
    if let Target::Iroh { node, relay } = target {
        return iroh_pair(*node, relay, req)
            .await
            .map_err(|e| Error::new(format!("{target}: {e}")))?;
    }
    let opened = open(target)
        .await
        .map_err(|e| Error::new(format!("{target}: {e}")))?;
    let body = serde_json::to_vec(req).map_err(Error::from_display)?;
    let http = Request::post("/pair")
        .header(header::HOST, target.authority())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .map_err(Error::from_display)?;
    let send = async {
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(opened.io)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        sender.send_request(http).await
    };
    let res = match send.await {
        Ok(r) => r,
        Err(e) => return Err(Error::new(explain(target, &opened.stderr, e).await)),
    };
    let status = res.status();
    let bytes = Limited::new(res.into_body(), 64 * 1024)
        .collect()
        .await
        .map_err(Error::from_display)?
        .to_bytes();
    if status == StatusCode::OK {
        return serde_json::from_slice(&bytes).map_err(Error::from_display);
    }
    let said = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned));
    Err(Error::new(
        said.unwrap_or_else(|| format!("{target}: HTTP {status}")),
    ))
}

/// `POST /pair` on a stream: the body in, the answer out.
async fn iroh_pair(
    node: EndpointId,
    relay: &Relay,
    req: &PairRequest,
) -> io::Result<Result<PairReply>> {
    let (mut send, mut recv) = iroh_stream(node, relay, ALPN_PAIR).await?;
    let body = serde_json::to_vec(req).map_err(io::Error::other)?;
    send.write_all(&body).await.map_err(io::Error::other)?;
    send.finish().map_err(io::Error::other)?;
    let answer = recv
        .read_to_end(64 * 1024)
        .await
        .map_err(io::Error::other)?;
    let v: serde_json::Value = serde_json::from_slice(&answer).map_err(io::Error::other)?;
    Ok(match v.get("error").and_then(|e| e.as_str()) {
        Some(e) => Err(Error::new(e)),
        None => serde_json::from_value(v).map_err(Error::from_display),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(
            Target::parse("ssh://josh@mini:2222?port=7400").unwrap(),
            Target::Ssh {
                user: Some("josh".into()),
                host: "mini".into(),
                ssh_port: Some(2222),
                port: 7400
            }
        );
        let t = Target::parse("ws://[fd7a:115c:a1e0::5]").unwrap();
        assert_eq!(t.authority(), format!("[fd7a:115c:a1e0::5]:{DEFAULT_PORT}"));
        assert_eq!(
            Target::parse("wss://mac.tail.ts.net").unwrap(),
            Target::Wss {
                host: "mac.tail.ts.net".into(),
                port: 443
            }
        );
        let node = SecretKey::from_bytes(&[7; 32]).public();
        let paid = format!("iroh://{node}?relay=https%3A%2F%2Fr.example.com&token=t");
        assert_eq!(
            Target::parse(&paid).unwrap(),
            Target::Iroh {
                node,
                relay: Relay::At("https://r.example.com".parse().unwrap(), Some("t".into()))
            }
        );
        assert_eq!(
            Target::shown(&paid),
            format!("iroh://{node}?relay=https%3A%2F%2Fr.example.com")
        );
        assert_eq!(
            Target::parse(&format!("iroh://{node}")).unwrap(),
            Target::Iroh {
                node,
                relay: Relay::N0
            }
        );
        for bad in [
            "iroh://nope",
            "mini",
            "ssh://-oProxyCommand=x",
            "ssh://-l@host",
            "ssh://h?port=x",
        ] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            ssh_args(Some("josh"), "mini", Some(2222), 7391).join(" "),
            "-T -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -W 127.0.0.1:7391 -p 2222 -l josh -- mini"
        );
    }

    #[tokio::test]
    async fn ws_reaches_only_private_addresses() {
        let t = Target::parse("ws://192.0.2.1:7391").unwrap();
        let e = websocket(&t, "/ws").await.err().unwrap();
        assert!(e.contains("not encrypted"), "{e}");
    }

    #[test]
    fn a_tls_config_builds() {
        tls_config().unwrap();
    }
}
