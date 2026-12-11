//! Failed pairing and token attempts by address: too many in a minute locks the address out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const WINDOW: Duration = Duration::from_secs(60);
const MAX_ADDRESSES: usize = 1024;

pub(super) struct Throttle {
    max_failures: u32,
    seen: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl Throttle {
    pub fn new(max_failures: u32) -> Self {
        Self {
            max_failures,
            seen: Mutex::default(),
        }
    }

    pub fn locked(&self, ip: IpAddr) -> bool {
        self.seen
            .lock()
            .get(&ip)
            .is_some_and(|(n, since)| *n >= self.max_failures && since.elapsed() < WINDOW)
    }

    pub fn failed(&self, ip: IpAddr) {
        let mut seen = self.seen.lock();
        if seen.len() >= MAX_ADDRESSES {
            seen.retain(|_, (_, since)| since.elapsed() < WINDOW);
            if seen.len() >= MAX_ADDRESSES {
                seen.clear();
            }
        }
        let e = seen.entry(ip).or_insert((0, Instant::now()));
        if e.1.elapsed() >= WINDOW {
            *e = (0, Instant::now());
        }
        e.0 += 1;
        if e.0 == self.max_failures {
            e.1 = Instant::now();
            tracing::warn!("remote: {ip} is locked out after {} failed attempts", e.0);
        }
    }
}
