//! Streams to the ports of this machine's workspaces, and on to a managed machine's.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use bytes::Bytes;
use tokio::net::TcpStream;

use super::Hub;
use super::conn::Conn;
use crate::client::RemoteClient;
use crate::devices::DeviceKind;
use crate::ports::{Agents, Frame, Open, Used, What, carry, sink};
use crate::protocol::View;

const CONNECT: Duration = Duration::from_secs(10);
/// At once, for one client.
pub(super) const CONNECTING: usize = 4;

pub(super) fn receive(hub: &Arc<Hub>, conn: &Arc<Conn>, message: &Bytes) {
    let Some(Frame { stream, what }) = Frame::decode(message) else {
        return;
    };
    let What::Open(open) = what else {
        return conn.streams.receive(Frame::new(stream, what));
    };
    let opened = match &open.place {
        _ if conn.device.kind != DeviceKind::Desktop => Err("a phone may not open ports".into()),
        None => here(hub, conn, stream, open),
        Some(_) if open.agents.is_some() => Err("a sandbox's model tunnel is its Manager's".into()),
        Some(_) => relay(hub, conn, stream, open),
    };
    if let Err(why) = opened {
        conn.bulk.push(&Frame::new(stream, What::Reset(why)));
    }
}

const MANY: &str = "too many connections at once";

fn here(hub: &Arc<Hub>, conn: &Arc<Conn>, id: u32, open: Open) -> Result<(), String> {
    let (sink, inbox) = sink();
    if !conn.streams.add(id, sink) {
        return Err(MANY.into());
    }
    if conn.closed() {
        conn.streams.remove(id);
        return Ok(());
    }
    let (hub, conn) = (Arc::clone(hub), Arc::clone(conn));
    tokio::spawn(async move {
        match (open.agents, &hub.opts.agents) {
            // It waits until a CLI here connects to its model.
            (Some(Agents::Model), Some(a)) => return a.model.park(conn, id, inbox),
            (Some(Agents::Model), None) => {
                let why = "this machine signs its own model requests";
                conn.bulk.push(&Frame::new(id, What::Reset(why.into())));
                conn.streams.remove(id);
                return;
            }
            (None, _) => {}
        }
        let connected = tokio::time::timeout(CONNECT, connect(&hub, &conn, &open)).await;
        match connected.unwrap_or_else(|_| Err("it did not answer in time".into())) {
            Ok(tcp) => {
                conn.bulk.push(&Frame::new(id, What::Opened));
                carry(tcp, id, &conn.bulk, inbox).await;
            }
            Err(why) => conn.bulk.push(&Frame::new(id, What::Reset(why))),
        }
        conn.streams.remove(id);
    });
    Ok(())
}

/// A port is reached only while it is the workspace's, and only on loopback.
async fn connect(hub: &Hub, conn: &Conn, open: &Open) -> Result<TcpStream, String> {
    let port = workspace_port(hub, open).await?;
    // A burst that comes at once would overflow a server with a short queue.
    let _turn = conn.connecting.acquire().await;
    let mut why = String::new();
    for ip in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ] {
        match TcpStream::connect((ip, port)).await {
            Ok(tcp) => {
                let _ = tcp.set_nodelay(true);
                return Ok(tcp);
            }
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
            Err(e) => why = e.to_string(),
        }
    }
    Err(match why.as_str() {
        "" => format!("nothing listens on port {port}"),
        why => format!("port {port}: {why}"),
    })
}

async fn workspace_port(hub: &Hub, open: &Open) -> Result<u16, String> {
    let ports = hub.services.terminal.list_ports(&open.workspace).await;
    let ports = ports.map_err(|e| e.message)?;
    let port = match open.port {
        0 => ports.iter().find(|p| p.own).map(|p| p.port),
        n => ports.iter().find(|p| p.port == n).map(|p| p.port),
    };
    port.ok_or_else(|| match open.port {
        0 => "this workspace has no port".to_owned(),
        n => format!("nothing of this workspace listens on port {n}"),
    })
}

/// A stream on its way to a machine: what each direction has used of its window, and how many
/// directions ended.
#[derive(Default)]
struct Hop {
    up: Used,
    down: Used,
    opened: AtomicBool,
    ended: AtomicU8,
}

impl Hop {
    /// Whether the stream goes on after `what`, sent in the direction that uses `mine`.
    fn passes(&self, what: &What, mine: &Used, theirs: &Used) -> Result<bool, String> {
        match what {
            What::Data(b) if !b.is_empty() && mine.sent(b.len()) => Ok(true),
            What::More(n) if theirs.more(*n) => Ok(true),
            What::Opened if !self.opened.swap(true, Ordering::AcqRel) => Ok(true),
            What::End => Ok(self.ended.fetch_add(1, Ordering::AcqRel) == 0),
            What::Reset(_) => Ok(false),
            _ => Err("more was sent than may be".into()),
        }
    }
}

fn relay(hub: &Arc<Hub>, conn: &Arc<Conn>, id: u32, open: Open) -> Result<(), String> {
    let router = hub.opts.router.as_ref();
    let router = router
        .filter(|_| conn.view == View::All)
        .ok_or("this machine manages no others for you")?;
    let place = open.place.as_deref().unwrap_or_default();
    let client = router.managed_client(place).map_err(|e| e.message)?;
    let hop = Arc::new(Hop::default());

    let down = {
        let (conn, hop) = (Arc::clone(conn), Arc::clone(&hop));
        move |what: What| {
            let passes = hop.passes(&what, &hop.down, &hop.up);
            let goes_on = *passes.as_ref().unwrap_or(&false);
            let what = passes.map_or_else(What::Reset, |_| what);
            conn.bulk.push(&Frame::new(id, what));
            if !goes_on {
                conn.streams.remove(id);
            }
            goes_on
        }
    };
    let open = Open {
        place: None,
        ..open
    };
    let theirs = client.open_stream(open, Arc::new(down))?;
    let up = {
        let client: Arc<RemoteClient> = Arc::clone(&client);
        let theirs = theirs.clone();
        move |what: What| {
            let passes = hop.passes(&what, &hop.up, &hop.down);
            let goes_on = *passes.as_ref().unwrap_or(&false);
            let what = passes.map_or_else(What::Reset, |_| what);
            theirs.out.push(&Frame::new(theirs.id, what));
            if !goes_on {
                client.close_stream(theirs.id);
            }
            goes_on
        }
    };
    if !conn.streams.add(id, Arc::new(up)) {
        theirs
            .out
            .push(&Frame::new(theirs.id, What::Reset(MANY.into())));
        client.close_stream(theirs.id);
        return Err(MANY.into());
    }
    // It may have failed before this end was there to be told.
    if !client.has_stream(theirs.id) {
        conn.streams.remove(id);
    }
    if conn.closed() {
        conn.streams.reset("the connection ended");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a hop passes on waits in the other side's queue, which only windows bound.
    #[test]
    fn a_hop_passes_nothing_that_no_window_bounds() {
        for what in [
            What::Data(Bytes::new()),
            What::Opened,
            What::End,
            What::More(1),
            What::More(0),
        ] {
            let hop = Hop::default();
            let passed = (0..1000)
                .take_while(|_| hop.passes(&what, &hop.down, &hop.up) == Ok(true))
                .count();
            assert!(passed < 2, "{what:?}");
        }
        // Who took what was sent may be sent more.
        let hop = Hop::default();
        let data = What::Data(Bytes::from_static(b"abc"));
        assert_eq!(hop.passes(&data, &hop.up, &hop.down), Ok(true));
        assert_eq!(hop.passes(&What::More(3), &hop.down, &hop.up), Ok(true));
        assert!(hop.passes(&What::More(1), &hop.down, &hop.up).is_err());
    }
}
