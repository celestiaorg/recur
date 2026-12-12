//! A sandbox's way to its Manager's model proxy (`docs/places.md`, Sandboxes). A box opens
//! nothing, so its Manager keeps a few `Agents::Model` streams open to it, which wait here. The
//! box's CLIs have a loopback proxy of this host as their `HTTPS_PROXY`: a `CONNECT` to a model
//! host goes down a waiting stream, and anything else to the gate as before, or straight out
//! where the provider has no gate.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::conn::Conn;
use crate::ports::{Frame, Inbox, What, carry};

/// How long a model connection waits for a stream from the Manager: a box's first turn can
/// begin before its Manager parked any.
const TAKE: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 8 << 10;
const DIAL: Duration = Duration::from_secs(30);

/// A sandbox's engine, whose agents reach their models through its Manager.
#[derive(Clone)]
pub struct BoxAgents {
    pub engine: Arc<recur_engine::Engine>,
    pub(crate) model: Arc<Parked>,
}

impl BoxAgents {
    /// `port`: of the loopback proxy the box's CLIs are given; 0 picks one.
    pub fn new(engine: Arc<recur_engine::Engine>, port: u16) -> Self {
        Self {
            engine,
            model: Arc::new(Parked {
                port,
                bound: AtomicU16::new(0),
                started: AtomicBool::new(false),
                waiting: Mutex::default(),
                manager: Mutex::default(),
                starved: AtomicBool::new(false),
                added: Notify::new(),
                gate: gate(std::env::var("RECUR_GATE").ok()),
            }),
        }
    }

    /// The port of the loopback proxy, once a server started it; 0 before.
    pub fn model_port(&self) -> u16 {
        self.model.bound.load(Ordering::Relaxed)
    }

    /// Why the Manager cannot sign a model request now; `None` while it can, or before it was
    /// first seen (a CLI then waits for its stream as for any). Its connection may close late
    /// (a relay in between keeps it open), so a connection that waited in vain says so too.
    pub fn away(&self) -> Option<String> {
        let (conn, name) = self.model.manager.lock().clone()?;
        let starved = self.model.starved.load(Ordering::Relaxed);
        (conn.closed() || starved).then(|| {
            format!(
                "{name} is not connected. This sandbox's agents reach their models through it: retry when it is back."
            )
        })
    }

    /// Starts the loopback proxy, once.
    pub(crate) fn start(&self) {
        if self.model.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let (parked, engine) = (Arc::clone(&self.model), Arc::clone(&self.engine));
        tokio::spawn(async move {
            match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, parked.port)).await {
                Ok(l) => {
                    let port = l.local_addr().map_or(0, |a| a.port());
                    parked.bound.store(port, Ordering::Relaxed);
                    listen(l, parked, engine).await;
                }
                Err(e) => tracing::warn!("model tunnel: port {}: {e}", parked.port),
            }
        });
    }
}

/// `host:port` of the gate's proxy (`http://gate:3128`).
fn gate(url: Option<String>) -> Option<String> {
    let url = url?;
    let rest = url.strip_prefix("http://").unwrap_or(&url);
    let at = rest.trim_end_matches('/');
    (!at.is_empty()).then(|| at.to_owned())
}

/// The Manager's streams that wait for a connection.
pub(crate) struct Parked {
    port: u16,
    bound: AtomicU16,
    started: AtomicBool,
    waiting: Mutex<VecDeque<Waiting>>,
    /// The connection and name of the Manager that parked a stream last.
    manager: Mutex<Option<(Arc<Conn>, String)>>,
    /// A connection waited for a stream in vain, and none came since.
    starved: AtomicBool,
    added: Notify,
    gate: Option<String>,
}

struct Waiting {
    conn: Arc<Conn>,
    id: u32,
    inbox: Inbox,
}

impl Parked {
    pub(super) fn park(&self, conn: Arc<Conn>, id: u32, inbox: Inbox) {
        *self.manager.lock() = Some((Arc::clone(&conn), conn.device.name.clone()));
        self.starved.store(false, Ordering::Relaxed);
        self.waiting.lock().push_back(Waiting { conn, id, inbox });
        self.added.notify_one();
    }

    /// A stream that was taken for a connection that went away before it was used.
    fn put_back(&self, s: Waiting) {
        self.waiting.lock().push_front(s);
        self.added.notify_one();
    }

    /// A stream whose connection and Manager are still there.
    async fn take(&self) -> Option<Waiting> {
        let until = tokio::time::Instant::now() + TAKE;
        loop {
            let added = self.added.notified();
            {
                let mut w = self.waiting.lock();
                while let Some(s) = w.pop_front() {
                    if !s.conn.closed() && s.conn.streams.has(s.id) {
                        return Some(s);
                    }
                    s.conn.streams.remove(s.id);
                }
            }
            if tokio::time::timeout_at(until, added).await.is_err() {
                self.starved.store(true, Ordering::Relaxed);
                return None;
            }
        }
    }
}

async fn listen(l: TcpListener, parked: Arc<Parked>, engine: Arc<recur_engine::Engine>) {
    loop {
        let Ok((tcp, _)) = l.accept().await else {
            continue;
        };
        let hosts: Vec<String> = crate::github_login::proxy_logins(&engine, true)
            .iter()
            .flat_map(|l| l.routes())
            .map(|r| r.host.into_owned())
            .collect();
        let parked = Arc::clone(&parked);
        tokio::spawn(async move {
            let _ = tcp.set_nodelay(true);
            if let Err(e) = one(tcp, &parked, &hosts).await {
                tracing::debug!("model tunnel: {e}");
            }
        });
    }
}

async fn one(mut tcp: TcpStream, parked: &Parked, hosts: &[String]) -> std::io::Result<()> {
    let head = read_head(&mut tcp).await?;
    let text = String::from_utf8_lossy(&head);
    let target = text
        .strip_prefix("CONNECT ")
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (host, port) = target.rsplit_once(':').unwrap_or((&target, ""));
    if port == "443" && hosts.iter().any(|h| h == host) {
        let Some(s) = parked.take().await else {
            tracing::info!("model tunnel: no stream from the Manager for {host}");
            let no = b"HTTP/1.1 502 Bad Gateway\r\nx-recur: the Manager is not connected\r\ncontent-length: 0\r\n\r\n";
            return tcp.write_all(no).await;
        };
        // A CLI may give up while it waits: the stream then waits for the next one.
        if let Err(e) = tcp
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
        {
            parked.put_back(s);
            return Err(e);
        }
        s.conn.bulk.push(&Frame::new(s.id, What::Opened));
        carry(tcp, s.id, &s.conn.bulk, s.inbox).await;
        s.conn.streams.remove(s.id);
        return Ok(());
    }
    let mut out = match &parked.gate {
        Some(gate) => {
            let mut out = dial(gate).await?;
            out.write_all(&head).await?;
            out
        }
        None if !target.is_empty() => {
            let out = dial(&target).await?;
            tcp.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            out
        }
        // Plain HTTP (`HTTP_PROXY`): the request goes as it is, in absolute form.
        None => match plain_target(&text) {
            Some(at) => {
                let mut out = dial(&at).await?;
                out.write_all(&head).await?;
                out
            }
            None => {
                let no = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n";
                return tcp.write_all(no).await;
            }
        },
    };
    tokio::io::copy_bidirectional(&mut tcp, &mut out).await?;
    Ok(())
}

/// `host:port` of a plain-HTTP proxy request (`GET http://host[:port]/path HTTP/1.1`).
fn plain_target(head: &str) -> Option<String> {
    let uri = head.split_whitespace().nth(1)?;
    let authority = uri.strip_prefix("http://")?.split('/').next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    match host.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => Some(host.to_owned()),
        _ if !host.is_empty() => Some(format!("{host}:80")),
        _ => None,
    }
}

async fn dial(at: &str) -> std::io::Result<TcpStream> {
    let tcp = tokio::time::timeout(DIAL, TcpStream::connect(at)).await;
    let tcp = tcp.map_err(|_| std::io::Error::other(format!("{at} did not answer")))??;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// A request's head, up to its empty line. Byte by byte: what follows it is the tunnel's.
async fn read_head(tcp: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err(std::io::Error::other("the request's head is too long"));
        }
        head.push(tcp.read_u8().await?);
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_request_names_where_it_goes() {
        let get = |l: &str| plain_target(&format!("{l}\r\nHost: x\r\n\r\n"));
        assert_eq!(
            get("GET http://deb.debian.org/debian/ HTTP/1.1").as_deref(),
            Some("deb.debian.org:80")
        );
        assert_eq!(
            get("GET http://h:8080/x HTTP/1.1").as_deref(),
            Some("h:8080")
        );
        assert_eq!(get("GET /x HTTP/1.1"), None);
    }

    #[test]
    fn the_gate_is_where_https_proxy_said() {
        assert_eq!(
            gate(Some("http://gate:3128".into())).as_deref(),
            Some("gate:3128")
        );
        assert_eq!(
            gate(Some("http://10.1.2.2:3128/".into())).as_deref(),
            Some("10.1.2.2:3128")
        );
        assert_eq!(gate(Some(String::new())), None);
        assert_eq!(gate(None), None);
    }
}
