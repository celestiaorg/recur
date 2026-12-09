//! One client's outbound queue, bounded by bytes: events overflow it (the connection closes and
//! resyncs), replies wait for room. A managed machine's events have a share of it: over that they
//! are dropped, and the client is told to read that machine again once the share is sent.

use std::collections::{HashMap, VecDeque};

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use crate::protocol::{HostFrame, text};

pub(super) struct Outbox {
    limit: usize,
    queue: Mutex<Queue>,
    filled: Notify,
    drained: Notify,
}

#[derive(Default)]
struct Queue {
    /// With the machine, for one that has a share.
    frames: VecDeque<(Utf8Bytes, Option<String>)>,
    bytes: usize,
    shares: HashMap<String, Share>,
    closed: bool,
}

#[derive(Default)]
struct Share {
    bytes: usize,
    missed: bool,
}

impl Queue {
    fn push(&mut self, frame: Utf8Bytes) {
        self.bytes += frame.len();
        self.frames.push_back((frame, None));
    }

    /// Its share is sent: what was dropped is read again.
    fn settle(&mut self, place: &str) {
        let settled = |s: &mut Share| s.bytes == 0 && std::mem::take(&mut s.missed);
        if self.shares.get_mut(place).is_some_and(settled) {
            let resync = HostFrame::Resync {
                seq: 0,
                place: Some(place.to_owned()),
            };
            self.push_of(place, text(&resync).into());
        }
    }

    fn push_of(&mut self, place: &str, frame: Utf8Bytes) {
        self.bytes += frame.len();
        self.shares.entry(place.to_owned()).or_default().bytes += frame.len();
        self.frames.push_back((frame, Some(place.to_owned())));
    }
}

impl Outbox {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            queue: Mutex::default(),
            filled: Notify::new(),
            drained: Notify::new(),
        }
    }

    /// Queues an event. False when the client is too far behind to take it.
    #[must_use]
    pub fn event(&self, frame: Utf8Bytes) -> bool {
        let mut q = self.queue.lock();
        if q.bytes + frame.len() > self.limit {
            return false;
        }
        q.push(frame);
        drop(q);
        self.filled.notify_one();
        true
    }

    /// Queues a managed machine's event. False when it is dropped.
    #[must_use]
    pub fn event_of(&self, place: &str, frame: Utf8Bytes) -> bool {
        let mut q = self.queue.lock();
        // The rest is for the others and this machine itself.
        let full = q.bytes + frame.len() > self.limit / 4 * 3;
        let share = q.shares.entry(place.to_owned()).or_default();
        let taken = !full && !share.missed && share.bytes + frame.len() <= self.limit / 4;
        if taken {
            q.push_of(place, frame);
        } else {
            share.missed = true;
            q.settle(place);
        }
        drop(q);
        self.filled.notify_one();
        taken
    }

    /// Queues a reply once half the queue is free, so a large one leaves room for events.
    pub async fn reply(&self, frame: Utf8Bytes) {
        loop {
            let drained = self.drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            {
                let mut q = self.queue.lock();
                if q.closed {
                    return;
                }
                if q.frames.is_empty() || q.bytes + frame.len() <= self.limit / 2 {
                    q.push(frame);
                    break;
                }
            }
            drained.await;
        }
        self.filled.notify_one();
    }

    /// The next frame to send; `None` once closed.
    pub async fn next(&self) -> Option<Utf8Bytes> {
        loop {
            let filled = self.filled.notified();
            {
                let mut q = self.queue.lock();
                if q.closed {
                    return None;
                }
                if let Some((frame, place)) = q.frames.pop_front() {
                    q.bytes -= frame.len();
                    if let Some(place) = place {
                        if let Some(share) = q.shares.get_mut(&place) {
                            share.bytes -= frame.len();
                        }
                        q.settle(&place);
                    }
                    drop(q);
                    self.drained.notify_waiters();
                    return Some(frame);
                }
            }
            filled.await;
        }
    }

    pub fn close(&self) {
        let mut q = self.queue.lock();
        q.closed = true;
        q.frames.clear();
        drop(q);
        self.filled.notify_one();
        self.drained.notify_waiters();
    }
}
