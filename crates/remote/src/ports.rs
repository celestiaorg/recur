//! Connections to a workspace's ports as streams of a WebSocket (`docs/places.md`, Ports): the
//! frames, the queue that keeps them behind calls and events, and what moves bytes between a
//! stream and a socket.
//!
//! A frame is binary: the kind, the stream's id, and the rest. Each side may have [`WINDOW`] bytes
//! of a stream on their way that the other has not passed on, so a side that does not read holds
//! up its own stream and no other, and a stream holds no more than that in memory on any hop.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use bytes::{BufMut as _, Bytes, BytesMut};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};

/// Bytes of one stream that were sent one way and not passed on yet.
pub(crate) const WINDOW: usize = 256 * 1024;
/// Streams of one connection.
pub(crate) const MAX_STREAMS: usize = 256;
const PIECE: usize = 32 * 1024;
/// What a connection has queued of all its streams before they wait.
const QUEUE: usize = 256 * 1024;
const HEAD: usize = 5;
const MAX_REASON: usize = 512;
/// Frames without bytes of one stream that wait to be read: an honest peer has one for each
/// quarter of the window, and how it began and ended.
const MAX_WAITING: usize = 16;

/// What a stream is to reach, in the machine's own ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Open {
    pub workspace: String,
    /// 0 is the workspace's own port (`$RECUR_PORT`) wherever it runs.
    pub port: u16,
    /// The machine of a Manager's it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// A sandbox's way to its Manager's model proxy, instead of a workspace's port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Agents>,
}

/// What a Manager reaches of a sandbox whose model requests it signs (`docs/places.md`,
/// Sandboxes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Agents {
    /// A stream that waits in it for a connection of a CLI to a model host, which goes on to the
    /// Manager's model proxy.
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum What {
    /// Client to host only.
    Open(Open),
    /// It is connected.
    Opened,
    Data(Bytes),
    /// Nothing follows in this direction.
    End,
    /// This many more bytes may be sent.
    More(u32),
    /// The stream is over, and why.
    Reset(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub stream: u32,
    pub what: What,
}

impl Frame {
    pub fn new(stream: u32, what: What) -> Self {
        Self { stream, what }
    }

    pub fn encode(&self) -> Bytes {
        let open;
        let (kind, rest): (u8, &[u8]) = match &self.what {
            What::Open(o) => {
                open = serde_json::to_vec(o).unwrap_or_default();
                (0, &open)
            }
            What::Opened => (1, &[]),
            What::Data(b) => (2, b),
            What::End => (3, &[]),
            What::More(n) => (4, &n.to_be_bytes()),
            What::Reset(why) => (5, &why.as_bytes()[..why.floor_char_boundary(MAX_REASON)]),
        };
        let mut out = BytesMut::with_capacity(HEAD + rest.len());
        out.put_u8(kind);
        out.put_u32(self.stream);
        out.put_slice(rest);
        out.freeze()
    }

    pub fn decode(b: &Bytes) -> Option<Self> {
        let (kind, rest) = (b.first()?, b.slice_ref(b.get(HEAD..)?));
        let stream = u32::from_be_bytes(b.get(1..HEAD)?.try_into().ok()?);
        let what = match kind {
            0 => What::Open(serde_json::from_slice(&rest).ok()?),
            1 => What::Opened,
            2 => What::Data(rest),
            3 => What::End,
            4 => What::More(u32::from_be_bytes(rest[..].try_into().ok()?)),
            5 => {
                let why = &rest[..rest.len().min(MAX_REASON)];
                What::Reset(String::from_utf8_lossy(why).into_owned())
            }
            _ => return None,
        };
        Some(Self { stream, what })
    }
}

/// The stream frames a connection has to send, behind its calls and events.
#[derive(Default)]
pub(crate) struct Queue {
    state: Mutex<Queued>,
    /// When bytes of a stream last went this way, in Unix ms.
    bytes_at: AtomicI64,
    filled: Notify,
    drained: Notify,
}

#[derive(Default)]
struct Queued {
    frames: VecDeque<Bytes>,
    bytes: usize,
    closed: bool,
}

impl Queue {
    /// Queues at once what the windows bound already.
    pub fn push(&self, f: &Frame) {
        if matches!(f.what, What::Data(_)) {
            self.bytes_at
                .store(crate::devices::now_ms(), Ordering::Relaxed);
        }
        let frame = f.encode();
        let mut q = self.state.lock();
        if q.closed {
            return;
        }
        q.bytes += frame.len();
        q.frames.push_back(frame);
        drop(q);
        self.filled.notify_one();
    }

    pub fn bytes_at(&self) -> i64 {
        self.bytes_at.load(Ordering::Relaxed)
    }

    /// Waits for room first. False once closed.
    async fn push_slow(&self, f: &Frame) -> bool {
        loop {
            let drained = self.drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            {
                let q = self.state.lock();
                if q.closed {
                    return false;
                }
                if q.bytes < QUEUE {
                    break;
                }
            }
            drained.await;
        }
        self.push(f);
        true
    }

    /// The next frame, which waits for one; `None` once closed.
    pub async fn next(&self) -> Option<Bytes> {
        loop {
            let filled = self.filled.notified();
            {
                let mut q = self.state.lock();
                if q.closed {
                    return None;
                }
                if let Some(f) = q.frames.pop_front() {
                    q.bytes -= f.len();
                    drop(q);
                    self.drained.notify_waiters();
                    return Some(f);
                }
            }
            filled.await;
        }
    }

    pub fn close(&self) {
        let mut q = self.state.lock();
        q.closed = true;
        q.frames.clear();
        q.bytes = 0;
        drop(q);
        self.filled.notify_one();
        self.drained.notify_waiters();
    }
}

/// How much of a stream's window one direction has used, for a hop that only passes it on.
#[derive(Default)]
pub(crate) struct Used(AtomicUsize);

impl Used {
    /// False when more was sent than may be.
    pub fn sent(&self, n: usize) -> bool {
        self.0.fetch_add(n, Ordering::Relaxed) + n <= WINDOW
    }

    /// False for what was not sent.
    pub fn more(&self, n: u32) -> bool {
        let took = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |u| {
                u.checked_sub(n as usize)
            });
        n > 0 && took.is_ok()
    }
}

/// Where a connection's incoming frames go, by stream.
#[derive(Default)]
pub(crate) struct Streams(Mutex<HashMap<u32, Sink>>);

/// Takes a stream's frame, and says whether it wants more.
pub(crate) type Sink = Arc<dyn Fn(What) -> bool + Send + Sync>;

impl Streams {
    /// False when there are too many, or the id is taken.
    pub fn add(&self, id: u32, sink: Sink) -> bool {
        let mut all = self.0.lock();
        if all.len() >= MAX_STREAMS || all.contains_key(&id) {
            return false;
        }
        all.insert(id, sink);
        true
    }

    pub fn remove(&self, id: u32) {
        self.0.lock().remove(&id);
    }

    /// Frames of a stream nobody has are dropped.
    pub fn receive(&self, f: Frame) {
        let sink = self.0.lock().get(&f.stream).cloned();
        if let Some(sink) = sink
            && !sink(f.what)
        {
            self.remove(f.stream);
        }
    }

    /// The connection is gone.
    pub fn reset(&self, why: &str) {
        let all = std::mem::take(&mut *self.0.lock());
        for sink in all.into_values() {
            sink(What::Reset(why.to_owned()));
        }
    }

    pub fn has(&self, id: u32) -> bool {
        self.0.lock().contains_key(&id)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.lock().len()
    }
}

/// A sink that hands a stream's frames to [`pump`]. More than the window, or than
/// [`MAX_WAITING`], ends the stream.
pub(crate) fn sink() -> (Sink, Inbox) {
    let (tx, rx) = mpsc::unbounded_channel();
    let used = Arc::new(Used::default());
    let waiting = Arc::new(AtomicUsize::new(0));
    let (theirs, unread) = (Arc::clone(&used), Arc::clone(&waiting));
    let sink = move |what: What| {
        let may = match &what {
            What::Data(b) => !b.is_empty() && theirs.sent(b.len()),
            What::Reset(_) => true,
            _ => unread.fetch_add(1, Ordering::Relaxed) < MAX_WAITING,
        };
        let goes_on = may && !matches!(what, What::Reset(_));
        let what = if may {
            what
        } else {
            What::Reset("more was sent than may be".into())
        };
        tx.send(what).is_ok() && goes_on
    };
    (Arc::new(sink), Inbox { rx, used, waiting })
}

pub(crate) struct Inbox {
    pub rx: mpsc::UnboundedReceiver<What>,
    used: Arc<Used>,
    waiting: Arc<AtomicUsize>,
}

/// Moves bytes between a connection and a stream until both directions ended. One that broke is
/// reset on both sides, so that what was cut short never looks complete.
pub(crate) async fn carry(mut tcp: TcpStream, id: u32, out: &Queue, inbox: Inbox) {
    let (from, to) = tcp.split();
    if !pump(from, to, id, out, inbox).await && drained(&tcp).await {
        let _ = tcp.set_zero_linger();
    }
}

/// [`carry`] for a stream within this process.
pub(crate) async fn pipe<S>(io: S, id: u32, out: &Queue, inbox: Inbox)
where
    S: AsyncRead + AsyncWrite,
{
    let (from, to) = tokio::io::split(io);
    pump(from, to, id, out, inbox).await;
}

/// macOS loses a reset on loopback while there is something unsent, and the other side waits
/// forever. Measured: 12% of those whose reader was slow, none without anything unsent.
#[cfg(target_os = "macos")]
async fn drained(tcp: &TcpStream) -> bool {
    use std::os::fd::AsRawFd as _;

    const PATIENCE: u32 = 500;
    for _ in 0..PATIENCE {
        let (mut unsent, mut len) = (0, size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: the socket is open as long as `tcp`, and the option is one int.
        #[allow(unsafe_code)]
        let got = unsafe {
            libc::getsockopt(
                tcp.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NWRITE,
                (&raw mut unsent).cast(),
                &raw mut len,
            )
        };
        if got != 0 || unsent == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

#[cfg(not(target_os = "macos"))]
async fn drained(_: &TcpStream) -> bool {
    true
}

/// False when it broke.
async fn pump<R, W>(mut from: R, mut to: W, id: u32, out: &Queue, inbox: Inbox) -> bool
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Inbox {
        mut rx,
        used,
        waiting,
    } = inbox;
    let credit = AtomicUsize::new(WINDOW);
    let more = Notify::new();
    let (ended, over) = oneshot::channel();
    let sending = async {
        loop {
            let may = loop {
                let added = more.notified();
                match credit.load(Ordering::Acquire) {
                    0 => added.await,
                    n => break n.min(PIECE),
                }
            };
            let mut buf = BytesMut::with_capacity(may);
            let what = match (&mut from).take(may as u64).read_buf(&mut buf).await? {
                0 => What::End,
                n => {
                    credit.fetch_sub(n, Ordering::AcqRel);
                    What::Data(buf.freeze())
                }
            };
            let end = what == What::End;
            if !out.push_slow(&Frame::new(id, what)).await || end {
                break;
            }
        }
        std::io::Result::Ok(over.await.is_ok())
    };
    let receiving = async {
        let mut passed = 0;
        let mut ended = Some(ended);
        while let Some(what) = rx.recv().await {
            if !matches!(what, What::Data(_)) {
                waiting.fetch_sub(1, Ordering::Relaxed);
            }
            match what {
                What::Data(b) => {
                    to.write_all(&b).await?;
                    passed += b.len();
                    if passed >= WINDOW / 4 {
                        used.more(passed as u32);
                        out.push(&Frame::new(id, What::More(passed as u32)));
                        passed = 0;
                    }
                }
                What::End => {
                    let _ = to.shutdown().await;
                    if let Some(e) = ended.take() {
                        let _ = e.send(());
                    }
                }
                What::More(n) => {
                    // A peer that gives more than it took gets nothing for it.
                    let _ = credit.try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                        Some((c + n as usize).min(WINDOW))
                    });
                    more.notify_one();
                }
                What::Opened | What::Open(_) => {}
                What::Reset(_) => break,
            }
        }
        std::io::Result::Ok(false)
    };
    let end = tokio::select! {
        e = sending => e,
        e = receiving => e,
    };
    end.unwrap_or_else(|e| {
        out.push(&Frame::new(id, What::Reset(e.to_string())));
        false
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;

    fn all() -> Vec<What> {
        vec![
            What::Open(Open {
                workspace: "w".into(),
                port: 5173,
                place: None,
                agents: None,
            }),
            What::Open(Open {
                workspace: String::new(),
                port: 0,
                place: None,
                agents: Some(Agents::Model),
            }),
            What::Opened,
            What::Data(Bytes::from_static(b"abc")),
            What::End,
            What::More(7),
            What::Reset("gone".into()),
        ]
    }

    #[test]
    fn frames_come_back_and_rubbish_does_not() {
        for what in all() {
            let f = Frame::new(0xdead_beef, what);
            assert_eq!(Frame::decode(&f.encode()), Some(f));
        }
        for bad in [
            &b""[..],
            b"\x02",
            b"\x02\0\0\0",
            b"\x09\0\0\0\x01",
            b"\x04\0\0\0\x01ab",
            b"\0\0\0\0\x01{",
        ] {
            assert_eq!(Frame::decode(&Bytes::from_static(bad)), None, "{bad:?}");
        }
        let long = Frame::new(1, What::Reset("ü".repeat(4000)));
        assert!(long.encode().len() <= HEAD + MAX_REASON);
        let longer = Bytes::from([&b"\x05\0\0\0\x01"[..], &[b'x'; 4000]].concat());
        assert!(Frame::decode(&longer).unwrap().encode().len() <= HEAD + MAX_REASON);
        let what = Frame::decode(&longer).unwrap().what;
        assert!(matches!(what, What::Reset(why) if why.len() == MAX_REASON));
    }

    #[tokio::test]
    async fn a_side_that_does_not_read_is_sent_a_window_and_no_more() {
        let out = Queue::default();
        let (sink, inbox) = sink();
        let (mut near, far) = duplex(64 * 1024);
        let (r, w) = tokio::io::split(far);
        let pumping = pump(r, w, 1, &out, inbox);
        let feeding = async {
            let chunk = vec![7u8; 16 * 1024];
            // As much as fits in the pipe and the window.
            while let Ok(Ok(())) = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                near.write_all(&chunk),
            )
            .await
            {}
            near
        };
        let got = Arc::new(AtomicUsize::new(0));
        let reading = async {
            while let Some(f) = out.next().await {
                if let Some(Frame {
                    what: What::Data(b),
                    ..
                }) = Frame::decode(&f)
                {
                    got.fetch_add(b.len(), Ordering::Relaxed);
                }
            }
        };
        tokio::select! {
            _ = pumping => panic!("ended"),
            () = reading => panic!("closed"),
            _ = feeding => {}
        }
        assert_eq!(got.load(Ordering::Relaxed), WINDOW);
        drop(sink);
    }

    #[tokio::test]
    async fn a_peer_that_sends_more_than_it_may_loses_the_stream() {
        let (sink, mut inbox) = sink();
        let piece = || What::Data(Bytes::from(vec![0; PIECE]));
        for _ in 0..WINDOW / PIECE {
            assert!(sink(piece()));
        }
        assert!(!sink(piece()), "one too many");
        let mut last = None;
        inbox.rx.close();
        while let Some(w) = inbox.rx.recv().await {
            last = Some(w);
        }
        assert!(matches!(last, Some(What::Reset(_))));
    }

    /// What carries no bytes is in no window.
    #[test]
    fn a_peer_that_floods_without_bytes_loses_the_stream() {
        for what in [
            What::Data(Bytes::new()),
            What::Opened,
            What::End,
            What::More(1),
        ] {
            let (sink, inbox) = sink();
            let taken = (0..1000).take_while(|_| sink(what.clone())).count();
            assert!(taken < 100, "{what:?}");
            assert!(inbox.rx.len() < 100, "{what:?}");
        }
    }

    #[tokio::test]
    async fn each_direction_ends_by_itself() {
        let out = Queue::default();
        let (sink, inbox) = sink();
        let (mut near, far) = duplex(1024);
        let (r, w) = tokio::io::split(far);
        let pumping = pump(r, w, 1, &out, inbox);
        let talking = async {
            near.write_all(b"ask").await.unwrap();
            near.shutdown().await.unwrap();
            for want in [What::Data(Bytes::from_static(b"ask")), What::End] {
                let f = Frame::decode(&out.next().await.unwrap()).unwrap();
                assert_eq!(f.what, want);
            }
            // The answer comes after this side ended.
            sink(What::Data(Bytes::from_static(b"answer")));
            sink(What::End);
            let mut said = String::new();
            near.read_to_string(&mut said).await.unwrap();
            assert_eq!(said, "answer");
        };
        assert!(tokio::join!(pumping, talking).0);
    }

    #[tokio::test]
    async fn what_is_cut_short_does_not_look_complete() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut near = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (far, _) = l.accept().await.unwrap();
        let (out, (sink, inbox)) = (Queue::default(), sink());
        sink(What::Data(Bytes::from_static(b"half")));
        sink(What::Reset("gone".into()));
        carry(far, 1, &out, inbox).await;
        let mut got = Vec::new();
        let end = near.read_to_end(&mut got).await;
        assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    }

    #[test]
    fn a_connection_has_so_many_streams() {
        let streams = Streams::default();
        for id in 0..MAX_STREAMS as u32 {
            assert!(streams.add(id, sink().0));
        }
        assert!(!streams.add(9999, sink().0));
        streams.remove(3);
        assert!(!streams.add(4, sink().0), "taken");
        assert!(streams.add(9999, sink().0));
        streams.reset("gone");
        assert_eq!(streams.len(), 0);
    }
}
