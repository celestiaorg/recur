//! What each client's calls returned, so a call sent again after a reconnect returns the first
//! result and never runs twice.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::oneshot;

/// Clients remembered per device; a device reconnects as a new client when its app restarts.
const MAX_CLIENTS: usize = 8;

/// What to do with a call that arrived.
pub(super) enum Begin {
    /// Run it, after the previous call of its lane.
    Run(Option<oneshot::Receiver<()>>, Option<oneshot::Sender<()>>),
    /// It is running; the result goes to the client when it is done.
    Running,
    Done(Arc<str>),
    /// Its result was forgotten: it may have run.
    Forgotten,
    Busy,
}

#[derive(Default)]
struct Client {
    /// `None` while the call runs.
    calls: BTreeMap<u64, Option<Arc<str>>>,
    done_bytes: usize,
    /// Finished calls, the oldest result first.
    done: VecDeque<u64>,
    /// Calls up to this id may have run and been forgotten.
    forgotten: u64,
    /// The last call of each lane, for calls that must keep their order.
    lanes: HashMap<String, oneshot::Receiver<()>>,
    used: u64,
}

pub(super) struct Memory {
    max_calls: usize,
    max_bytes: usize,
    max_running: usize,
    /// By device, then client.
    devices: Mutex<HashMap<String, HashMap<String, Client>>>,
    clock: std::sync::atomic::AtomicU64,
}

impl Memory {
    pub fn new(max_calls: usize, max_bytes: usize, max_running: usize) -> Self {
        Self {
            max_calls,
            max_bytes,
            max_running,
            devices: Mutex::default(),
            clock: Default::default(),
        }
    }

    /// Registers a client; true when it was already known.
    pub fn resume(&self, device: &str, client: &str) -> bool {
        let used = self
            .clock
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut devices = self.devices.lock();
        let clients = devices.entry(device.to_owned()).or_default();
        if let Some(c) = clients.get_mut(client) {
            c.used = used;
            return true;
        }
        if clients.len() >= MAX_CLIENTS
            && let Some(oldest) = clients
                .iter()
                .filter(|(_, c)| c.calls.values().all(Option::is_some))
                .min_by_key(|(_, c)| c.used)
                .map(|(k, _)| k.clone())
        {
            clients.remove(&oldest);
        }
        clients.insert(
            client.to_owned(),
            Client {
                used,
                ..Client::default()
            },
        );
        false
    }

    pub fn begin(&self, device: &str, client: &str, id: u64, lane: Option<String>) -> Begin {
        let mut devices = self.devices.lock();
        let running: usize = devices.get(device).map_or(0, |clients| {
            clients
                .values()
                .flat_map(|c| c.calls.values())
                .filter(|c| c.is_none())
                .count()
        });
        let Some(c) = devices.get_mut(device).and_then(|d| d.get_mut(client)) else {
            return Begin::Forgotten;
        };
        match c.calls.get(&id) {
            Some(None) => return Begin::Running,
            Some(Some(done)) => return Begin::Done(Arc::clone(done)),
            None if id <= c.forgotten => return Begin::Forgotten,
            None if running >= self.max_running => return Begin::Busy,
            None => {}
        }
        c.calls.insert(id, None);
        let Some(lane) = lane else {
            return Begin::Run(None, None);
        };
        c.lanes
            .retain(|_, prev| matches!(prev.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let (tx, rx) = oneshot::channel();
        Begin::Run(c.lanes.insert(lane, rx), Some(tx))
    }

    pub fn finish(&self, device: &str, client: &str, id: u64, result: Arc<str>) {
        let mut devices = self.devices.lock();
        let Some(c) = devices.get_mut(device).and_then(|d| d.get_mut(client)) else {
            return;
        };
        c.done_bytes += result.len();
        c.calls.insert(id, Some(result));
        c.done.push_back(id);
        while c.done.len() > 1
            && (c.done.len() > self.max_calls || c.done_bytes > self.max_bytes)
            && let Some(old) = c.done.pop_front()
        {
            if let Some(Some(r)) = c.calls.remove(&old) {
                c.done_bytes -= r.len();
            }
            c.forgotten = c.forgotten.max(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_kept_then_forgotten_never_rerun() {
        let m = Memory::new(2, 1 << 20, 8);
        assert!(!m.resume("d", "c"));
        assert!(m.resume("d", "c"));
        for id in 1..=3 {
            assert!(matches!(m.begin("d", "c", id, None), Begin::Run(..)));
            assert!(matches!(m.begin("d", "c", id, None), Begin::Running));
            m.finish("d", "c", id, format!("r{id}").into());
        }
        assert!(matches!(m.begin("d", "c", 1, None), Begin::Forgotten));
        assert!(matches!(m.begin("d", "c", 3, None), Begin::Done(r) if &*r == "r3"));
        assert!(matches!(m.begin("d", "other", 1, None), Begin::Forgotten));
    }

    /// A turn's send lasts through hundreds of later calls; its result is the newest all the same.
    #[test]
    fn the_result_of_a_long_call_is_kept() {
        let m = Memory::new(2, 1 << 20, 8);
        m.resume("d", "c");
        for id in 1..=9 {
            m.begin("d", "c", id, None);
            if id > 1 {
                m.finish("d", "c", id, "r".into());
            }
        }
        assert!(matches!(m.begin("d", "c", 1, None), Begin::Running));
        m.finish("d", "c", 1, "reply".into());
        assert!(matches!(m.begin("d", "c", 1, None), Begin::Done(r) if &*r == "reply"));
        assert!(matches!(m.begin("d", "c", 9, None), Begin::Done(_)));
        assert!(matches!(m.begin("d", "c", 8, None), Begin::Forgotten));
    }

    #[test]
    fn bounded_by_bytes_and_by_calls_in_flight() {
        let m = Memory::new(100, 10, 2);
        m.resume("d", "c");
        for id in 1..=2 {
            m.begin("d", "c", id, None);
        }
        assert!(matches!(m.begin("d", "c", 3, None), Begin::Busy));
        m.finish("d", "c", 1, "12345678".into());
        m.finish("d", "c", 2, "12345678".into());
        assert!(matches!(m.begin("d", "c", 1, None), Begin::Forgotten));
        assert!(matches!(m.begin("d", "c", 2, None), Begin::Done(_)));
    }

    #[tokio::test]
    async fn a_lane_keeps_order() {
        let m = Memory::new(8, 1 << 20, 8);
        m.resume("d", "c");
        let Begin::Run(None, Some(first)) = m.begin("d", "c", 1, Some("t".into())) else {
            panic!()
        };
        let Begin::Run(Some(prev), _second) = m.begin("d", "c", 2, Some("t".into())) else {
            panic!()
        };
        drop(first);
        let _ = prev.await;
    }
}
