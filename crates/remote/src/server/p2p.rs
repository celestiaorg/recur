//! Phones that open the page on Recur's website, and desktops, reach the host over iroh
//! (`docs/remote.md`, Phone page). The connection is to the host's NodeId, which the pairing link
//! pins; one stream carries the frames `/ws` or `/runner` does, or one pairing.

use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Builder, Connection, Incoming, RecvStream, SendStream, presets};
use iroh::{Endpoint, RelayConfig, RelayMode, RelayUrl, SecretKey};
use recur_phone_link::{ALPN_PAIR, ALPN_RUNNER, ALPN_WS, n0_relays};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::task::TaskTracker;

use super::{
    HEADER_TIMEOUT, Hub, Hubs, MAX_CONNECTIONS, MAX_HELLO, MAX_PAIR_BODY, conn, ws_config,
};

/// The relays a host's iroh endpoint uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relay {
    /// n0's public relays, and its lookup of a NodeId's relay.
    N0,
    /// A paid or self-hosted `iroh-relay`, which the pairing link names, and its login if it
    /// needs one.
    At(RelayUrl, Option<String>),
}

impl Relay {
    /// The relay a pairing link must name, when the page cannot look it up.
    pub fn url(&self) -> Option<&RelayUrl> {
        match self {
            Self::At(url, _) => Some(url),
            Self::N0 => None,
        }
    }

    /// The relay's login, which the pairing link carries too.
    pub fn token(&self) -> Option<&str> {
        match self {
            Self::At(_, token) => token.as_deref(),
            Self::N0 => None,
        }
    }
}

/// Every iroh client counts as this one address in the failure throttle: a browser makes up its
/// NodeId, so a paired device still gets in while it is locked.
const ADDRESS: IpAddr = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// An endpoint on `relay`, for a host or the client that dials it.
pub(crate) fn builder(relay: &Relay) -> Builder {
    match relay {
        Relay::N0 => Endpoint::builder(presets::N0).relay_mode(RelayMode::Custom(n0_relays())),
        Relay::At(url, token) => {
            let mut config = RelayConfig::from(url.clone());
            if let Some(t) = token {
                config = config.with_auth_token(t);
            }
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Custom([config].into_iter().collect()))
        }
    }
}

pub(super) async fn start(
    hubs: Hubs,
    relay: &Relay,
    key: [u8; 32],
    tasks: &TaskTracker,
) -> io::Result<Endpoint> {
    let ep = builder(relay)
        .secret_key(SecretKey::from_bytes(&key))
        .alpns(vec![
            ALPN_WS.to_vec(),
            ALPN_PAIR.to_vec(),
            ALPN_RUNNER.to_vec(),
        ])
        .bind()
        .await
        .map_err(|e| io::Error::other(format!("iroh endpoint: {e}")))?;
    tasks.spawn(accept(hubs, ep.clone(), tasks.clone()));
    Ok(ep)
}

async fn accept(hubs: Hubs, ep: Endpoint, tasks: TaskTracker) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let incoming = tokio::select! {
            () = hubs.own.stop.cancelled() => break,
            i = ep.accept() => i,
        };
        let Some(incoming) = incoming else { break };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let hubs = hubs.clone();
        tasks.spawn(async move {
            let slot = Arc::new(slot);
            if let Some(conn) = open(incoming).await {
                let stop = hubs.own.stop.clone();
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = serve(hubs, &conn, slot) => {
                        // Closing drops what the peer has not read yet, such as why it was refused.
                        let _ = tokio::time::timeout(CLOSE_GRACE, conn.closed()).await;
                    }
                }
                conn.close(0u32.into(), b"");
            }
        });
    }
    ep.close().await;
}

async fn open(incoming: Incoming) -> Option<Connection> {
    tokio::time::timeout(HEADER_TIMEOUT, incoming)
        .await
        .ok()?
        .ok()
}

async fn serve(hubs: Hubs, conn: &Connection, slot: Arc<OwnedSemaphorePermit>) {
    let Ok(Ok((send, recv))) = tokio::time::timeout(HEADER_TIMEOUT, conn.accept_bi()).await else {
        return;
    };
    let alpn = conn.alpn();
    if alpn == ALPN_PAIR {
        return pair(&hubs.own, send, recv).await;
    }
    let io: Box<dyn crate::client::Io> = Box::new(tokio::io::join(recv, send));
    let ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(ws_config(MAX_HELLO))).await;
    match alpn {
        ALPN_WS => conn::run(hubs, ws, ADDRESS).await,
        ALPN_RUNNER if hubs.own.opts.router.is_some() => {
            conn::machine(hubs, ws, ADDRESS, slot).await;
        }
        _ => {}
    }
}

/// `POST /pair` over a stream: its body in, its answer out.
async fn pair(hub: &Hub, mut send: SendStream, mut recv: RecvStream) {
    let read = recv.read_to_end(MAX_PAIR_BODY);
    let answer = match tokio::time::timeout(HEADER_TIMEOUT, read).await {
        Ok(Ok(body)) => super::pair_answer(hub, ADDRESS, &body).1,
        _ => serde_json::json!({ "error": "unreadable request" }),
    };
    let _ = send.write_all(answer.to_string().as_bytes()).await;
    let _ = send.finish();
}
