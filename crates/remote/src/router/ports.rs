//! Ports of other machines' workspaces at `localhost` here (`docs/places.md`, Ports). Nothing
//! listens unless a person asked, and then on loopback only.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use recur_services::events::MachinesChanged;
use recur_services::machines::Forward;
use recur_services::{AppEvent, Error, Result};
use socket2::{Domain, Socket, Type};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::Router;
use crate::ports::MAX_STREAMS;

/// How long a new connection waits for its machine to be back.
const BACK: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Forwards(Mutex<Vec<Arc<Held>>>);

struct Held {
    workspace: String,
    port: u16,
    local: u16,
    reserved: bool,
    open: AtomicUsize,
    /// Connections so far.
    count: AtomicUsize,
    /// Why one failed, of the connection with that number.
    error: Mutex<(usize, String)>,
    stop: CancellationToken,
}

impl Held {
    fn forward(&self) -> Forward {
        Forward {
            workspace_id: self.workspace.clone(),
            port: self.port,
            local: self.local,
            reserved: self.reserved,
            open: self.open.load(Ordering::Relaxed),
            error: self.error.lock().1.clone(),
        }
    }
}

/// Whether some program here has `port`, on loopback or on every address.
fn taken(port: u16) -> bool {
    let bound = |domain, ip: IpAddr| {
        let s = Socket::new(domain, Type::STREAM, None)?;
        if domain == Domain::IPV6 {
            s.set_only_v6(true)?;
        }
        // Connections that just ended are in nobody's way.
        s.set_reuse_address(true)?;
        s.bind(&SocketAddr::new(ip, port).into())
    };
    let used = |r: io::Result<()>| r.is_err_and(|e| e.kind() != io::ErrorKind::AddrNotAvailable);
    // Not listened on.
    used(bound(Domain::IPV4, Ipv4Addr::UNSPECIFIED.into()))
        || used(bound(Domain::IPV6, Ipv6Addr::UNSPECIFIED.into()))
}

/// Both loopback addresses: what a browser makes of `localhost` is either.
async fn both(port: u16) -> io::Result<(u16, Vec<TcpListener>)> {
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let port = v4.local_addr()?.port();
    match TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        Ok(v6) => Ok((port, vec![v4, v6])),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => Err(e),
        // There is no IPv6.
        Err(_) => Ok((port, vec![v4])),
    }
}

/// Numbers that programs here expect a service of this computer at: databases, queues, Docker,
/// Kubernetes, and every one that the system keeps for its own.
fn reserved(port: u16) -> bool {
    const SERVICES: [u16; 11] = [
        1433, 2375, 2376, 3306, 5432, 5672, 6379, 6443, 9200, 11211, 27017,
    ];
    port < 1024 || SERVICES.contains(&port)
}

async fn listen(want: Option<u16>) -> io::Result<(u16, Vec<TcpListener>)> {
    if let Some(want) = want.filter(|p| !taken(*p))
        && let Ok(l) = both(want).await
    {
        return Ok(l);
    }
    let mut last = io::Error::other("no port is free here");
    for _ in 0..16 {
        match both(0).await {
            Ok(l) => return Ok(l),
            Err(e) => last = e,
        }
    }
    Err(last)
}

impl Router {
    pub(super) fn list_forwards(&self) -> Vec<Forward> {
        self.forwards.0.lock().iter().map(|h| h.forward()).collect()
    }

    pub(super) async fn start_forward(
        self: Arc<Self>,
        workspace: String,
        port: u16,
        by_itself: bool,
    ) -> Result<Forward> {
        let is = |h: &&Arc<Held>| h.workspace == workspace && h.port == port;
        let key = self.place_of(&workspace);
        let key = key.ok_or_else(|| Error::new("That workspace is on this machine."))?;
        let known = self.forwards.0.lock().iter().find(is).map(|h| h.forward());
        match known {
            // A person asks for it now.
            Some(f) if f.reserved && !by_itself => self.end_forward(&workspace, port),
            Some(f) => return Ok(f),
            None => {}
        }
        let remote = self.remote(&key);
        let remote = remote.ok_or_else(|| Error::new("that machine was removed"))?;
        let name = remote.saved.lock().name.clone();
        // What is forwarded by itself is no person's act.
        if !by_itself {
            self.wake_for_port(&key).await?;
        }
        let ports = remote.services()?.terminal.list_ports(&workspace).await?;
        let there = match port {
            0 => ports.iter().find(|p| p.own),
            n => ports.iter().find(|p| p.port == n),
        };
        let there = there.ok_or_else(|| {
            Error::new(match port {
                0 => format!("That workspace has no port on {name}."),
                n => format!("No terminal of this workspace on {name} listens on port {n}."),
            })
        })?;
        let reserved = by_itself && reserved(there.port);
        let want = (!reserved).then_some(there.port);
        let (local, listeners) = listen(want).await.map_err(Error::from_display)?;
        let held = Arc::new(Held {
            workspace,
            port,
            local,
            reserved,
            open: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
            error: Mutex::default(),
            stop: CancellationToken::new(),
        });
        {
            let mut all = self.forwards.0.lock();
            // Asked for twice at once.
            let is = |h: &&Arc<Held>| h.workspace == held.workspace && h.port == port;
            if let Some(h) = all.iter().find(is) {
                return Ok(h.forward());
            }
            all.push(Arc::clone(&held));
        }
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS));
        for l in listeners {
            let (stop, slots) = (held.stop.clone(), Arc::clone(&slots));
            let (me, held) = (Arc::downgrade(&self), Arc::downgrade(&held));
            tokio::spawn(async move {
                loop {
                    let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                        return;
                    };
                    let tcp = tokio::select! {
                        () = stop.cancelled() => return,
                        t = l.accept() => t,
                    };
                    let (Some(me), Some(held)) = (me.upgrade(), held.upgrade()) else {
                        return;
                    };
                    match tcp {
                        Ok((tcp, _)) => {
                            tokio::spawn(async move {
                                let _slot = slot;
                                me.carry_one(&held, tcp).await;
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            });
        }
        self.forwards_changed();
        Ok(held.forward())
    }

    async fn carry_one(&self, held: &Held, tcp: TcpStream) {
        let _ = tcp.set_nodelay(true);
        held.open.fetch_add(1, Ordering::Relaxed);
        let number = held.count.fetch_add(1, Ordering::Relaxed);
        let carried = tokio::select! {
            () = held.stop.cancelled() => Ok(()),
            c = self.carry_to(held, tcp) => c,
        };
        held.open.fetch_sub(1, Ordering::Relaxed);
        let said = carried.err().unwrap_or_default();
        let changed = {
            let mut last = held.error.lock();
            // One from before may end later.
            let newer = number >= last.0;
            let changed = newer && last.1 != said;
            if newer {
                *last = (number, said);
            }
            changed
        };
        if changed {
            self.forwards_changed();
        }
    }

    /// Where the workspace is now, also when it moved since.
    async fn carry_to(&self, held: &Held, tcp: TcpStream) -> std::result::Result<(), String> {
        let Some(remote) = self.place_of(&held.workspace).and_then(|k| self.remote(&k)) else {
            self.end_forward(&held.workspace, held.port);
            return Ok(());
        };
        let client = remote.client().map_err(|e| e.message)?;
        let back = tokio::time::timeout(BACK, client.connected()).await;
        match back {
            Ok(Ok(_)) => client.carry(&held.workspace, held.port, tcp).await,
            Ok(Err(e)) => Err(e.message),
            Err(_) => Err(format!("{} is out of reach", remote.saved.lock().name)),
        }
    }

    pub(super) fn end_forward(&self, workspace: &str, port: u16) {
        let mut all = self.forwards.0.lock();
        let before = all.len();
        all.retain(|h| {
            let is = h.workspace == workspace && h.port == port;
            if is {
                h.stop.cancel();
            }
            !is
        });
        let changed = all.len() != before;
        drop(all);
        if changed {
            self.forwards_changed();
        }
    }

    /// Ends what is of no use any more: the workspace is here now, its machine was removed, or
    /// it is gone there.
    pub(super) fn sweep_forwards(&self) {
        for f in self.list_forwards() {
            let remote = self.place_of(&f.workspace_id).and_then(|k| self.remote(&k));
            let gone = remote.is_none_or(|r| {
                let rows = r.rows.lock();
                let row = rows.workspaces.iter().find(|w| w.id == f.workspace_id);
                row.is_some_and(|w| w.archived)
            });
            if gone {
                self.end_forward(&f.workspace_id, f.port);
            }
        }
    }

    fn forwards_changed(&self) {
        self.publish(AppEvent::MachinesChanged(MachinesChanged::default()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_port_that_someone_has_is_not_taken_over() {
        // Every way a program here may have it.
        for at in ["127.0.0.1", "0.0.0.0", "::1", "::"] {
            // Below those that connections are given, so that nothing has it once it is free.
            let ip: std::net::IpAddr = at.parse().unwrap();
            let from = 30_000 + (std::process::id() * 37 % 500) as u16;
            let mut all = (from..from + 2000).map(|p| std::net::TcpListener::bind((ip, p)));
            let theirs = all.find_map(|l| l.ok()).unwrap();
            let port = theirs.local_addr().unwrap().port();
            let (got, l) = listen(Some(port)).await.unwrap();
            assert_ne!(got, port, "{at}");
            assert!(l.iter().all(|l| l.local_addr().unwrap().ip().is_loopback()));
            drop(theirs);
            let (got, _l) = listen(Some(port)).await.unwrap();
            assert_eq!(got, port, "{at}: free again");
        }
    }
}
