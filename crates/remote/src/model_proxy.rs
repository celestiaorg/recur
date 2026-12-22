//! The Manager's model proxy (`docs/places.md`, Sandboxes): a sandbox's agent CLIs run in the box
//! with stand-in logins, and their connections to model hosts come here over `Agents::Model`
//! streams. It is in process and listens nowhere. It terminates TLS for the hosts the logins
//! name with a certificate of its own CA, which the box trusts, forwards the requests their
//! routes admit with the stand-in swapped for the real credential, streamed both ways
//! (WebSocket upgrades too), and refuses everything else with 403. The real credential lives
//! only here, for the length of a request; logs carry a path, never a header's value.

mod ca;

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Full, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use recur_agent::{Credential, ModelLogin, Via};
use rustls::crypto::CryptoProvider;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::io::{AsyncRead, AsyncWrite};

use ca::Ca;

/// The largest request a CLI sends a model (images and PDF pages included).
const MAX_BODY: usize = 64 << 20;

/// GitHub's own limit on a push and on a release asset.
// simplify: a lent request is held in memory whole so a stale login can be retried; streaming
// it would drop that retry and the buffer.
const MAX_LENT_BODY: usize = 2 << 30;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;
/// This machine's logins, with those it lends (GitHub's) when asked with `true`.
type Logins = Arc<dyn Fn(bool) -> Vec<Arc<dyn ModelLogin>> + Send + Sync>;

pub(crate) struct ModelProxy {
    ca: Ca,
    /// This machine's logins, asked for at each connection.
    logins: Logins,
    client: reqwest::Client,
    /// Where every host is reached instead of `https://<host>` (tests, and
    /// `RECUR_TEST_MODEL_UPSTREAM` for a Manager process under test).
    upstream: parking_lot::Mutex<Option<String>>,
    tls: Arc<CryptoProvider>,
}

impl ModelProxy {
    /// The proxy of the Manager whose data dir is `data_dir`.
    pub fn open(data_dir: &Path, logins: Logins) -> Result<Arc<Self>, String> {
        let client = recur_http::client(|b| {
            b.http1_only()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(30))
        });
        Ok(Arc::new(Self {
            ca: Ca::open(&data_dir.join("model-proxy"))?,
            logins,
            client,
            upstream: parking_lot::Mutex::new(std::env::var("RECUR_TEST_MODEL_UPSTREAM").ok()),
            tls: Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        }))
    }

    /// Reaches every host at `url` instead (tests).
    pub fn set_upstream(&self, url: &str) {
        *self.upstream.lock() = Some(url.to_owned());
    }

    /// The certificate a box trusts.
    pub fn ca_pem(&self) -> &str {
        &self.ca.pem
    }

    /// Serves one connection of a box's CLI until it ends, signing with the logins this machine
    /// lends only when `lend`.
    pub async fn serve<S>(self: &Arc<Self>, io: S, lend: bool)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let logins = Arc::new((self.logins)(lend));
        let hosts = logins
            .iter()
            .flat_map(|l| l.routes())
            .map(|r| r.host.into_owned())
            .collect();
        let resolver = Arc::new(Hosts {
            proxy: Arc::clone(self),
            hosts,
        });
        let config = rustls::ServerConfig::builder_with_provider(Arc::clone(&self.tls))
            .with_safe_default_protocol_versions()
            .map(|b| b.with_no_client_auth().with_cert_resolver(resolver));
        let Ok(mut config) = config else {
            return;
        };
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let tls = match acceptor.accept(io).await {
            Ok(tls) => tls,
            Err(e) => return tracing::info!("model proxy: refused a connection: {e}"),
        };
        let host = tls.get_ref().1.server_name().unwrap_or_default().to_owned();
        let me = Arc::clone(self);
        let service = hyper::service::service_fn(move |req| {
            let (me, host, logins) = (Arc::clone(&me), host.clone(), Arc::clone(&logins));
            async move { Ok::<_, Infallible>(me.handle(&host, &logins, req).await) }
        });
        let served = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(tls), service)
            .with_upgrades()
            .await;
        if let Err(e) = served {
            tracing::debug!("model proxy: {e}");
        }
    }

    async fn handle(
        &self,
        host: &str,
        logins: &[Arc<dyn ModelLogin>],
        mut req: Request<Incoming>,
    ) -> Response<Body> {
        let (method, path) = (
            req.method().as_str().to_owned(),
            req.uri().path().to_owned(),
        );
        let refuse = |why: &str| {
            tracing::info!("model proxy: refused {method} {host}{path}: {why}");
            error(
                StatusCode::FORBIDDEN,
                "Recur's model proxy does not forward this request from a sandbox.",
            )
        };
        let routed: Vec<_> = logins
            .iter()
            .filter_map(|l| {
                let r = l
                    .routes()
                    .into_iter()
                    .find(|r| r.takes(&method, host, &path));
                r.map(|r| (l, r))
            })
            .collect();
        if routed.is_empty() {
            return refuse("not allowed");
        }
        let named = req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok());
        if named.map(|n| n.strip_suffix(":443").unwrap_or(n)) != Some(host) {
            return refuse("another host");
        }
        if let Some((login, route)) = routed.iter().find(|(_, r)| r.via == Via::Served) {
            let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
                Ok(b) => b.to_bytes(),
                Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large."),
            };
            tracing::info!("model proxy: {method} {host}{path}: served");
            return match login.serve(route, &body).await {
                Ok(out) => {
                    let body = Full::new(Bytes::from(out)).map_err(|e| match e {});
                    Response::new(UnsyncBoxBody::new(body))
                }
                Err(e) => error(StatusCode::FORBIDDEN, &e),
            };
        }
        let bearer = req.headers().get(header::AUTHORIZATION);
        let bearer = bearer.and_then(|v| v.to_str().ok());
        let bearer = bearer
            .and_then(|b| b.strip_prefix("Bearer "))
            .unwrap_or_default();
        // A request whose route is open goes as it is; else the login whose stand-in it carries
        // signs it, and none at all when its credential cannot be read.
        let mut signer = None;
        let mut unread = None;
        for (l, r) in &routed {
            if r.via == Via::Open {
                signer = Some((*l, r.clone(), None));
                break;
            }
            match l.credential(r, false).await {
                Ok(c) if r.via == Via::Lent || (!bearer.is_empty() && c.stand_in == bearer) => {
                    signer = Some((*l, r.clone(), Some(c)));
                    break;
                }
                Ok(_) => {}
                Err(_) if r.via == Via::Lent => {
                    signer = Some((*l, r.clone(), None));
                    break;
                }
                Err(e) => unread = unread.or(Some((l.provider().to_owned(), e))),
            }
        }
        let Some((login, route, cred)) = signer else {
            return match unread {
                Some((provider, e)) => {
                    tracing::warn!("model proxy: {provider}: {e}");
                    error(StatusCode::FORBIDDEN, &e)
                }
                None => refuse("not the stand-in"),
            };
        };
        let upgrade = req.headers().contains_key(header::UPGRADE);
        let theirs = upgrade.then(|| hyper::upgrade::on(&mut req));
        let (parts, body) = req.into_parts();
        let cap = match route.via {
            Via::Lent => MAX_LENT_BODY,
            _ => MAX_BODY,
        };
        let body = match Limited::new(body, cap).collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large."),
        };
        if let Via::Answer(json) = route.via {
            tracing::info!("model proxy: {method} {host}{path}: answered");
            return answer(StatusCode::OK, json.to_owned());
        }
        let mut cred = cred.unwrap_or(Credential {
            headers: Vec::new(),
            stand_in: String::new(),
        });
        let mut refreshed = false;
        let res = loop {
            let sent = self
                .forward(host, &parts, body.clone(), &cred, upgrade)
                .await;
            match sent {
                Ok(r)
                    if r.status() == StatusCode::UNAUTHORIZED
                        && !refreshed
                        && matches!(route.via, Via::Signed | Via::Lent) =>
                {
                    refreshed = true;
                    match login.credential(&route, true).await {
                        Ok(c) => cred = c,
                        Err(e) => return error(StatusCode::FORBIDDEN, &e),
                    }
                }
                Ok(r) => break r,
                Err(e) => {
                    tracing::info!("model proxy: {method} {host}{path}: {e}");
                    let why = format!("Recur's model proxy did not reach {host}.");
                    return error(StatusCode::BAD_GATEWAY, &why);
                }
            }
        };
        tracing::info!("model proxy: {method} {host}{path}: {}", res.status());
        let status = res.status();
        let mut out = Response::builder().status(status.as_u16());
        let switching = status == reqwest::StatusCode::SWITCHING_PROTOCOLS;
        for (k, v) in res.headers() {
            if switching || !HOP.contains(&k.as_str()) {
                out = out.header(k.as_str(), v.as_bytes());
            }
        }
        if switching && let Some(theirs) = theirs {
            tokio::spawn(async move {
                let (Ok(up), Ok(down)) = (res.upgrade().await, theirs.await) else {
                    return;
                };
                let (mut up, mut down) = (up, TokioIo::new(down));
                let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
            });
            let empty = Full::new(Bytes::new()).map_err(|e| match e {});
            return out
                .body(UnsyncBoxBody::new(empty))
                .unwrap_or_else(|_| failed());
        }
        let chunks = futures::stream::unfold(Some(res), |res| async move {
            let mut res = res?;
            match res.chunk().await {
                Ok(Some(b)) => Some((Ok(Frame::data(b)), Some(res))),
                Ok(None) => None,
                Err(e) => Some((Err(std::io::Error::other(e)), None)),
            }
        });
        out.body(UnsyncBoxBody::new(StreamBody::new(chunks)))
            .unwrap_or_else(|_| failed())
    }

    async fn forward(
        &self,
        host: &str,
        parts: &hyper::http::request::Parts,
        body: Bytes,
        cred: &Credential,
        upgrade: bool,
    ) -> reqwest::Result<reqwest::Response> {
        let base = match self.upstream.lock().clone() {
            Some(u) => u,
            None => format!("https://{host}"),
        };
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
            .unwrap_or(reqwest::Method::GET);
        let mut req = self.client.request(method, format!("{base}{path}"));
        let swapped = |k: &str| {
            k == header::AUTHORIZATION.as_str() || cred.headers.iter().any(|(n, _)| n == k)
        };
        for (k, v) in &parts.headers {
            let hop = HOP.contains(&k.as_str()) && !(upgrade && k == header::UPGRADE);
            if !hop && !swapped(k.as_str()) && k != header::HOST && k != header::CONTENT_LENGTH {
                req = req.header(k.as_str(), v.as_bytes());
            }
        }
        for (k, v) in &cred.headers {
            req = req.header(k.as_str(), v);
        }
        if upgrade {
            req = req.header("connection", "upgrade");
        }
        req.body(body).send().await
    }
}

/// Headers of one hop.
const HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn error(status: StatusCode, message: &str) -> Response<Body> {
    let body = serde_json::json!({
        "type": "error",
        "error": {"type": "permission_error", "message": message},
    });
    answer(status, body.to_string())
}

fn answer(status: StatusCode, json: String) -> Response<Body> {
    let body = Full::new(Bytes::from(json)).map_err(|e| match e {});
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        HeaderName::from_static("x-recur"),
        HeaderValue::from_static("model proxy"),
    );
    let mut res = Response::new(UnsyncBoxBody::new(body));
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    res
}

fn failed() -> Response<Body> {
    error(StatusCode::BAD_GATEWAY, "Recur's model proxy failed.")
}

/// A certificate for each host a login names; no other name gets one, so its TLS fails.
struct Hosts {
    proxy: Arc<ModelProxy>,
    hosts: HashSet<String>,
}

impl std::fmt::Debug for Hosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(&self.hosts).finish()
    }
}

impl ResolvesServerCert for Hosts {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = hello.server_name()?;
        if !self.hosts.contains(host) {
            tracing::info!("model proxy: refused a connection to {host}");
            return None;
        }
        self.proxy.ca.leaf(host, &self.proxy.tls)
    }
}

#[cfg(test)]
#[path = "model_proxy_tests.rs"]
mod tests;
