//! Loopback ports to sandboxes' hosts behind a provider's URL that wants a token: a port adds it
//! to each request, so nothing outside reaches the host and nothing inside sees the token.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use reqwest::Method;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::driver::{Error, Result};

/// What every request is sent on with.
pub(crate) type Headers = Vec<(&'static str, String)>;

struct Relay {
    port: u16,
    task: tokio::task::AbortHandle,
    headers: Arc<Mutex<Headers>>,
}

/// For as long as this process runs.
static RELAYS: LazyLock<Mutex<HashMap<String, Relay>>> = LazyLock::new(Mutex::default);

/// The loopback port that `key` has, made the first time, to `url` with `headers` as last given.
/// `client` speaks HTTP/1.1, which WebSockets take.
pub(crate) fn open(
    client: &reqwest::Client,
    key: String,
    url: String,
    headers: Headers,
) -> Result<u16> {
    let mut all = RELAYS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(r) = all.get(&key)
        && !r.task.is_finished()
    {
        *r.headers.lock().unwrap_or_else(|p| p.into_inner()) = headers;
        return Ok(r.port);
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(Error::transient)?;
    listener.set_nonblocking(true).map_err(Error::transient)?;
    let port = listener.local_addr().map_err(Error::transient)?.port();
    let listener = tokio::net::TcpListener::from_std(listener).map_err(Error::transient)?;
    let shared = Arc::new(Mutex::new(headers));
    let (client, held) = (client.clone(), Arc::clone(&shared));
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let headers = held.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let (client, url) = (client.clone(), url.clone());
            tokio::spawn(async move {
                if let Err(e) = forward(&client, tcp, &url, &headers).await {
                    tracing::debug!("runners: port: {e}");
                }
            });
        }
    });
    all.insert(
        key,
        Relay {
            port,
            task: task.abort_handle(),
            headers: shared,
        },
    );
    Ok(port)
}

pub(crate) fn close(key: &str) {
    let mut all = RELAYS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(r) = all.remove(key) {
        r.task.abort();
    }
}

/// One request on a loopback connection, sent on with `headers` added; a WebSocket's is then
/// piped both ways. A client sends one request a connection: the answer closes it.
async fn forward(
    client: &reqwest::Client,
    mut tcp: tokio::net::TcpStream,
    url: &str,
    headers: &Headers,
) -> Result<()> {
    let mut head = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        let n = tcp.read(&mut chunk).await.map_err(Error::transient)?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&chunk[..n]);
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if head.len() > 64 << 10 {
            return Err(Error::Rejected("request headers are too long".into()));
        }
    };
    let mut rest = head.split_off(end);
    let head = String::from_utf8(head).map_err(Error::transient)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (
        first.next().unwrap_or_default(),
        first.next().unwrap_or("/"),
    );
    let method = Method::from_bytes(method.as_bytes()).map_err(Error::transient)?;
    if !path.starts_with('/') {
        return Err(Error::Rejected("not a path".into()));
    }
    let mut req = client.request(method, format!("{url}{path}"));
    let (mut upgrade, mut length) = (false, 0usize);
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        let (k, v) = (k.trim(), v.trim());
        match k.to_ascii_lowercase().as_str() {
            "host" | "connection" | "keep-alive" | "transfer-encoding" | "te" | "trailer" => {}
            "content-length" => length = v.parse().unwrap_or(0),
            "upgrade" => {
                upgrade = true;
                req = req.header(k, v);
            }
            _ => req = req.header(k, v),
        }
    }
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    if upgrade {
        req = req.header("connection", "Upgrade");
    } else {
        while rest.len() < length {
            let n = tcp.read(&mut chunk).await.map_err(Error::transient)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&chunk[..n]);
        }
        rest.truncate(length);
        req = req.body(std::mem::take(&mut rest));
    }
    let res = req
        .send()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    let status = res.status();
    let mut out = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );
    let switching = upgrade && status.as_u16() == 101;
    for (k, v) in res.headers() {
        let hop = [
            "connection",
            "keep-alive",
            "transfer-encoding",
            "content-length",
        ];
        if switching || !hop.contains(&k.as_str()) {
            out += &format!("{k}: {}\r\n", v.to_str().unwrap_or_default());
        }
    }
    if switching {
        tcp.write_all(format!("{out}\r\n").as_bytes())
            .await
            .map_err(Error::transient)?;
        let mut up = res
            .upgrade()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        if !rest.is_empty() {
            up.write_all(&rest).await.map_err(Error::transient)?;
        }
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut up).await;
        return Ok(());
    }
    let body = res
        .bytes()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    out += &format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    tcp.write_all(out.as_bytes())
        .await
        .map_err(Error::transient)?;
    tcp.write_all(&body).await.map_err(Error::transient)?;
    tcp.shutdown().await.map_err(Error::transient)
}
