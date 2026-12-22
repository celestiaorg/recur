//! The browser's end: a WebSocket's frames over an iroh stream to a host it knows by NodeId.
//! Browsers reach hosts only through a relay, which sees encrypted traffic and the two NodeIds.

use futures_util::lock::Mutex;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use iroh::endpoint::{RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMode};
use tokio::io::Join;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use wasm_bindgen::prelude::*;

use crate::{ALPN_PAIR, ALPN_WS, n0_relays, relay_url};

type Ws = WebSocketStream<Join<RecvStream, SendStream>>;

/// The largest answer to a pairing.
const MAX_PAIR_REPLY: usize = 16 * 1024;

fn js(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

/// An endpoint for one connection: n0's relays and its lookup by NodeId, or only `relay`, with
/// its login when it needs one (iroh sends it as `?token=` from a browser).
async fn dial(
    node: &str,
    relay: Option<String>,
    token: Option<String>,
    alpn: &[u8],
) -> Result<(Endpoint, iroh::endpoint::Connection), JsError> {
    console_error_panic_hook::set_once();
    let id: EndpointId = node.parse().map_err(js)?;
    let mut addr = EndpointAddr::new(id);
    let builder = match relay.filter(|r| !r.is_empty()) {
        None => Endpoint::builder(presets::N0).relay_mode(RelayMode::Custom(n0_relays())),
        Some(r) => {
            let url = relay_url(&r).map_err(js)?;
            addr = addr.with_relay_url(url.clone());
            let mut config = RelayConfig::from(url);
            if let Some(t) = token.filter(|t| !t.is_empty()) {
                config = config.with_auth_token(t);
            }
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Custom([config].into_iter().collect()))
        }
    };
    let ep = builder.bind().await.map_err(js)?;
    match ep.connect(addr, alpn).await {
        Ok(conn) => Ok((ep, conn)),
        Err(e) => {
            ep.close().await;
            Err(js(e))
        }
    }
}

/// Exchanges a pairing request (`POST /pair`'s JSON) for the host's answer.
#[wasm_bindgen]
pub async fn pair(
    node: String,
    relay: Option<String>,
    token: Option<String>,
    request: String,
) -> Result<String, JsError> {
    let (ep, conn) = dial(&node, relay, token, ALPN_PAIR).await?;
    let res = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(js)?;
        send.write_all(request.as_bytes()).await.map_err(js)?;
        send.finish().map_err(js)?;
        let out = recv.read_to_end(MAX_PAIR_REPLY).await.map_err(js)?;
        String::from_utf8(out).map_err(js)
    }
    .await;
    conn.close(0u32.into(), b"");
    ep.close().await;
    res
}

/// A connection to a host: text frames each way, as a WebSocket has.
#[wasm_bindgen]
pub struct Link {
    ep: Endpoint,
    tx: Mutex<SplitSink<Ws, Message>>,
    rx: Mutex<SplitStream<Ws>>,
}

#[wasm_bindgen]
impl Link {
    pub async fn connect(
        node: String,
        relay: Option<String>,
        token: Option<String>,
    ) -> Result<Link, JsError> {
        let (ep, conn) = dial(&node, relay, token, ALPN_WS).await?;
        let (send, recv) = conn.open_bi().await.map_err(js)?;
        let io = tokio::io::join(recv, send);
        let (tx, rx) = WebSocketStream::from_raw_socket(io, Role::Client, None)
            .await
            .split();
        Ok(Link {
            ep,
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
        })
    }

    pub async fn send(&self, text: String) -> Result<(), JsError> {
        self.tx
            .lock()
            .await
            .send(Message::text(text))
            .await
            .map_err(js)
    }

    /// The next text frame, or nothing once the connection ended.
    pub async fn recv(&self) -> Result<Option<String>, JsError> {
        let mut rx = self.rx.lock().await;
        loop {
            match rx.next().await {
                None | Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Ok(Message::Text(t))) => return Ok(Some(t.to_string())),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(js(e)),
            }
        }
    }

    pub async fn close(&self) {
        self.ep.close().await;
    }
}
