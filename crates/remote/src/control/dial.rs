//! This machine, offered to its Manager: it opens the connection, since the Manager may not reach
//! it, and then the Manager is the client.

use std::sync::Arc;
use std::time::Duration;

use futures::SinkExt as _;
use recur_services::machines::MachineState;
use tokio_tungstenite::tungstenite::Message;

use super::RemoteHost;
use crate::client::{Dial, End, answer, jitter, prove, websocket, woke};
use crate::devices::Device;
use crate::protocol::{APP_VERSION, ClientFrame, DialIn, HostFrame, PROTOCOL, View, text};
use crate::router::{Offer, Router};

const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Keeps the connection while the Manager may run things here. Ended the moment it may not.
pub(super) async fn run(host: Arc<RemoteHost>, router: Arc<Router>) {
    let mut offer = router.offer();
    loop {
        let now = offer.borrow_and_update().clone();
        let Some(now) = now else {
            if offer.changed().await.is_err() {
                return;
            }
            continue;
        };
        tokio::select! {
            changed = offer.changed() => if changed.is_err() { return },
            () = stay(&host, &router, &now) => {
                // Refused for good: until the person changes something.
                if offer.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Returns when the Manager refuses this machine.
async fn stay(host: &RemoteHost, router: &Arc<Router>, offer: &Offer) {
    router.set_offered(Some(MachineState::Connecting));
    let server = loop {
        match host.for_manager().await {
            Ok(s) => break s,
            Err(e) => {
                router.set_offered(Some(MachineState::Offline(e.to_string())));
                tokio::time::sleep(MAX_BACKOFF).await;
            }
        }
    };
    let mut backoff = MIN_BACKOFF;
    loop {
        match tokio::time::timeout(OPEN_TIMEOUT, open(host, offer)).await {
            Ok(Ok((ws, _guard, manager))) => {
                router.set_offered(Some(MachineState::Connected));
                tokio::select! {
                    () = server.serve_manager(ws, manager) => {}
                    () = woke() => {}
                }
                backoff = MIN_BACKOFF;
                let lost = "The connection was lost.".to_owned();
                router.set_offered(Some(MachineState::Offline(lost)));
            }
            Ok(Err(End::Refused(why))) => {
                return router.set_offered(Some(MachineState::Refused(why)));
            }
            Ok(Err(End::Lost { why, .. })) => {
                router.set_offered(Some(MachineState::Offline(why)));
            }
            Ok(Err(End::Closed)) => {}
            Err(_) => {
                let why = format!("{} did not answer in time", offer.target);
                router.set_offered(Some(MachineState::Offline(why)));
            }
        }
        tokio::select! {
            () = tokio::time::sleep(jitter(backoff)) => backoff = (backoff * 2).min(MAX_BACKOFF),
            () = woke() => backoff = MIN_BACKOFF,
        }
    }
}

async fn open(
    host: &RemoteHost,
    offer: &Offer,
) -> Result<
    (
        crate::client::Ws,
        Option<tokio_util::sync::DropGuard>,
        Device,
    ),
    End,
> {
    let lost = |why: String| End::Lost { why, served: false };
    let (mut ws, guard) = websocket(&offer.target, "/runner").await.map_err(lost)?;
    let token = prove(&mut ws, &offer.token, &Dial::To(offer.target.clone())).await?;
    let hello = ClientFrame::Hello {
        protocol: PROTOCOL,
        app: APP_VERSION.to_owned(),
        token,
        client: crate::devices::random_hex(8),
        last: None,
        view: View::Own,
        runner: Some(DialIn {
            machine: offer.machine.clone(),
            name: host.name.clone(),
        }),
    };
    ws.send(Message::text(text(&hello)))
        .await
        .map_err(|e| lost(e.to_string()))?;
    match answer(&mut ws).await? {
        HostFrame::Welcome(w) => Ok((ws, guard, Device::manager(&w.machine, &w.name))),
        _ => Err(lost("the Manager's answer could not be read".into())),
    }
}
