//! The PTY owner: a process of its own that holds terminals' PTY masters and their children, so
//! `recur-host` can restart or update without ending them. It knows nothing of workspaces or
//! emulation. It spawns, keeps a ring of each PTY's raw output, and hands a PTY to the
//! controller that attaches. Only the owner reads a PTY; the controller writes, resizes and asks
//! for the foreground group through the copy of the master fd it is given.
//!
//! One connection per PTY on `<dir>/pty-v<PROTOCOL>.sock` (0600, same uid, a token from
//! `pty-v<PROTOCOL>.token`). Request and reply are a little-endian `u32` length and JSON. The reply
//! to `spawn` and `attach` carries the master fd (SCM_RIGHTS) and is followed by the ring's bytes.
//! Then the owner sends frames (tag, `u32` length, payload: [`DATA`], [`EXIT`] with an `i32`), and
//! the controller may send the byte [`CLOSE`]. A controller that goes away leaves the PTY running.
//!
//! A protocol change bumps [`PROTOCOL`], which renames the files: a newer host never talks to an
//! older owner and starts its own beside it. The owner exits once it has no live PTY and no
//! controller for [`LINGER`], and hangs up its PTYs and exits when its socket file is removed.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use filedescriptor::{FileDescriptor, Pipe};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use parking_lot::Mutex;
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::manager::Raw;
use crate::ring::Ring;

pub const PROTOCOL: u32 = 1;
/// The argument that starts the binary as the owner: `<exe> --pty-owner <dir>`.
pub const FLAG: &str = "--pty-owner";
pub const LINGER: Duration = Duration::from_secs(10);

pub(crate) const DATA: u8 = 1;
pub(crate) const EXIT: u8 = 2;
pub(crate) const CLOSE: u8 = 3;

const MAX_MSG: usize = 4 << 20;
const START_WAIT: Duration = Duration::from_secs(5);
const READ_CHUNK: usize = crate::manager::READ_CHUNK;

fn file(dir: &Path, ext: &str) -> PathBuf {
    dir.join(format!("pty-v{PROTOCOL}.{ext}"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Request {
    pub v: u32,
    pub token: String,
    pub op: String,
    pub id: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<String>,
    pub cols: u16,
    pub rows: u16,
    /// Bytes of earlier output that follow the request, for the ring.
    pub seed: usize,
    /// The controller's own description of the PTY, returned as is by `list`.
    pub meta: serde_json::Value,
    /// A cap for the PTY's scope on Linux ([`crate::memory`]).
    pub memory: crate::memory::Limits,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Reply {
    pub error: String,
    pub pid: i32,
    /// Bytes of the ring that follow the reply.
    pub replay: usize,
    pub sessions: Vec<Listed>,
    /// Why a memory cap that was asked for is not applied.
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Listed {
    pub id: String,
    pub meta: serde_json::Value,
}

fn send_msg<T: Serialize>(s: &UnixStream, msg: &T, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    let len = (body.len() as u32).to_le_bytes();
    let fds: Vec<BorrowedFd<'_>> = fd.into_iter().collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        control.push(SendAncillaryMessage::ScmRights(&fds));
    }
    let n = rustix::net::sendmsg(s, &[IoSlice::new(&len)], &mut control, SendFlags::empty())?;
    let mut w = s;
    w.write_all(&len[n..])?;
    w.write_all(&body)
}

fn recv_msg<T: DeserializeOwned>(s: &UnixStream) -> io::Result<(T, Option<FileDescriptor>)> {
    let mut len = [0u8; 4];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = RecvFlags::empty();
    let got = rustix::net::recvmsg(s, &mut [IoSliceMut::new(&mut len)], &mut control, flags)?.bytes;
    if got == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut fd: Option<OwnedFd> = None;
    for m in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = m {
            fd = fd.or_else(|| fds.next());
        }
    }
    if let Some(fd) = &fd {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
    }
    let mut r = s;
    r.read_exact(&mut len[got..])?;
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_MSG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0; n];
    r.read_exact(&mut body)?;
    let msg = serde_json::from_slice(&body).map_err(io::Error::other)?;
    Ok((msg, fd.map(FileDescriptor::new)))
}

pub(crate) fn write_frame(mut w: impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    let mut head = [tag, 0, 0, 0, 0];
    head[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&head)?;
    w.write_all(payload)
}

/// One frame from the owner: `(tag, payload length)`, the payload read into `buf`.
pub(crate) fn read_frame(mut r: impl Read, buf: &mut [u8]) -> io::Result<(u8, usize)> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let n = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if n > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    r.read_exact(&mut buf[..n])?;
    Ok((head[0], n))
}

fn peer_uid(s: &UnixStream) -> io::Result<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let uid = nix::sys::socket::getsockopt(s, nix::sys::socket::sockopt::PeerCredentials)?.uid();
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let uid = nix::unistd::getpeereid(s)?.0.as_raw();
    Ok(uid)
}

// ---- the owner ----

/// `<exe> --pty-owner <dir>`: leaves the session of whoever started it, so a hangup there does
/// not reach the terminals, then [`serve`]s.
pub fn main(dir: &Path) -> i32 {
    let _ = nix::unistd::setsid();
    match serve(dir) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("recur pty owner: {e}");
            1
        }
    }
}

/// Serves `dir`'s socket until nothing is left to own. Returns at once when another owner of
/// this protocol holds the directory.
pub fn serve(dir: &Path) -> io::Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(file(dir, "lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let token = new_token()?;
    let token_path = file(dir, "token");
    let _ = std::fs::remove_file(&token_path);
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&token_path)?
        .write_all(token.as_bytes())?;
    let path = file(dir, "sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

    let owner = Arc::new(Owner {
        token,
        ptys: Mutex::default(),
        handshakes: AtomicUsize::new(0),
        conns: AtomicU64::new(0),
    });
    let mut quiet_since = Instant::now();
    loop {
        let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, PollTimeout::from(500u16)) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
        if fds[0].revents().is_some_and(|r| !r.is_empty())
            && let Ok((s, _)) = listener.accept()
        {
            owner.handshakes.fetch_add(1, Ordering::SeqCst);
            let o = owner.clone();
            let spawned = std::thread::Builder::new()
                .name("pty-conn".into())
                .spawn(move || {
                    let _ = o.serve_conn(s);
                    o.handshakes.fetch_sub(1, Ordering::SeqCst);
                });
            if spawned.is_err() {
                owner.handshakes.fetch_sub(1, Ordering::SeqCst);
            }
        }
        // Its directory is gone (removed with the data): nobody can reach these terminals again.
        if !path.exists() {
            for p in owner.ptys.lock().values() {
                p.stop.lock().take();
            }
            break;
        }
        if owner.in_use() {
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= LINGER {
            break;
        }
    }
    drop(listener);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&token_path);
    drop(lock);
    Ok(())
}

fn new_token() -> io::Result<String> {
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

struct Owner {
    token: String,
    ptys: Mutex<HashMap<String, Arc<Pty>>>,
    /// Connections that are attached to no PTY (yet).
    handshakes: AtomicUsize,
    conns: AtomicU64,
}

struct Pty {
    id: String,
    meta: serde_json::Value,
    pid: i32,
    master: Mutex<Option<FileDescriptor>>,
    st: Mutex<PtyState>,
    /// The controller asked to end it: forget it once it exits.
    closing: AtomicBool,
    /// Write end of the reader's stop pipe; dropping it releases the PTY.
    stop: Mutex<Option<FileDescriptor>>,
}

struct PtyState {
    ring: Ring,
    /// The attached controller, by connection number.
    conn: Option<(u64, UnixStream)>,
    exited: Option<i32>,
}

impl Owner {
    fn in_use(&self) -> bool {
        self.handshakes.load(Ordering::SeqCst) > 0
            || self.ptys.lock().values().any(|p| {
                // A PTY whose state is locked is busy, maybe writing to a slow controller.
                p.st.try_lock()
                    .is_none_or(|st| st.exited.is_none() || st.conn.is_some())
            })
    }

    fn serve_conn(self: &Arc<Self>, s: UnixStream) -> io::Result<()> {
        if peer_uid(&s)? != nix::unistd::getuid().as_raw() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (req, _) = recv_msg::<Request>(&s)?;
        let refuse = |error: String| {
            send_msg(
                &s,
                &Reply {
                    error,
                    ..Reply::default()
                },
                None,
            )
        };
        if req.v != PROTOCOL || req.token != self.token {
            return refuse("refused".into());
        }
        match req.op.as_str() {
            "list" => {
                let sessions = self
                    .ptys
                    .lock()
                    .values()
                    .map(|p| Listed {
                        id: p.id.clone(),
                        meta: p.meta.clone(),
                    })
                    .collect();
                send_msg(
                    &s,
                    &Reply {
                        sessions,
                        ..Reply::default()
                    },
                    None,
                )
            }
            "spawn" => {
                if req.seed > MAX_MSG {
                    return refuse("seed too large".into());
                }
                let mut seed = vec![0; req.seed];
                (&s).read_exact(&mut seed)?;
                match self.spawn(req, &seed) {
                    Ok((p, note)) => self.attach(&p, s, note.unwrap_or_default()),
                    Err(e) => refuse(e.to_string()),
                }
            }
            "attach" => {
                let p = self.ptys.lock().get(&req.id).cloned();
                match p {
                    Some(p) => self.attach(&p, s, String::new()),
                    None => refuse(format!("no terminal {:?}", req.id)),
                }
            }
            op => refuse(format!("unknown op {op:?}")),
        }
    }

    fn spawn(
        self: &Arc<Self>,
        req: Request,
        seed: &[u8],
    ) -> io::Result<(Arc<Pty>, Option<String>)> {
        if req.id.is_empty() || req.argv.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.ptys.lock().contains_key(&req.id) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: req.rows.max(1),
                cols: req.cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io::Error::other)?;
        let (argv, note) = crate::memory::wrap(req.argv, &req.memory, crate::scope::memory_scope);
        let mut cmd = CommandBuilder::from_argv(argv.iter().map(OsString::from).collect());
        cmd.cwd(&req.cwd);
        cmd.env_clear();
        for kv in &req.env {
            if let Some((k, v)) = kv.split_once('=') {
                cmd.env(k, v);
            }
        }
        let child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        drop(pair.slave);
        let raw = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("pty has no master fd"))?;
        let master = FileDescriptor::dup(&Raw(raw)).map_err(io::Error::other)?;
        let reader = FileDescriptor::dup(&Raw(raw)).map_err(io::Error::other)?;
        drop(pair.master);
        let stop = Pipe::new().map_err(io::Error::other)?;
        let mut ring = Ring::new(crate::manager::REPLAY_CAP);
        ring.write(seed);
        let pty = Arc::new(Pty {
            id: req.id,
            meta: req.meta,
            pid: child.process_id().map_or(0, |p| p as i32),
            master: Mutex::new(Some(master)),
            st: Mutex::new(PtyState {
                ring,
                conn: None,
                exited: None,
            }),
            closing: AtomicBool::new(false),
            stop: Mutex::new(Some(stop.write)),
        });
        self.ptys.lock().insert(pty.id.clone(), pty.clone());
        let (owner, p) = (self.clone(), pty.clone());
        std::thread::Builder::new()
            .name("pty-read".into())
            .spawn(move || owner.pump(&p, reader, stop.read, child))?;
        Ok((pty, note))
    }

    /// Hands the PTY to the controller on `s`: the master fd and the ring, then live output.
    /// Returns when that controller goes away.
    fn attach(&self, p: &Arc<Pty>, s: UnixStream, note: String) -> io::Result<()> {
        let n = self.conns.fetch_add(1, Ordering::SeqCst);
        let delivered = {
            let mut st = p.st.lock();
            let snap = st.ring.snapshot();
            let master = p.master.lock();
            send_msg(
                &s,
                &Reply {
                    pid: p.pid,
                    replay: snap.len(),
                    note,
                    ..Reply::default()
                },
                master.as_ref().map(|m| m.as_fd()),
            )?;
            (&s).write_all(&snap)?;
            match st.exited {
                Some(code) => {
                    write_frame(&s, EXIT, &code.to_le_bytes())?;
                    true
                }
                None => {
                    st.conn = Some((n, s.try_clone()?));
                    false
                }
            }
        };
        if delivered {
            self.ptys.lock().remove(&p.id);
            return Ok(());
        }
        self.handshakes.fetch_sub(1, Ordering::SeqCst);
        let mut b = [0u8; 1];
        loop {
            match (&s).read(&mut b) {
                Ok(1) if b[0] == CLOSE => {
                    p.closing.store(true, Ordering::SeqCst);
                    p.stop.lock().take();
                }
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let mut st = p.st.lock();
        if st.conn.as_ref().is_some_and(|(c, _)| *c == n) {
            st.conn = None;
        }
        drop(st);
        self.handshakes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Reads the PTY into the ring and the attached controller until it closes, then reaps the
    /// child and reports its status.
    fn pump(
        &self,
        p: &Arc<Pty>,
        mut reader: FileDescriptor,
        stop: FileDescriptor,
        mut child: Box<dyn Child + Send + Sync>,
    ) {
        let mut buf = vec![0u8; READ_CHUNK];
        loop {
            let mut fds = [
                PollFd::new(reader.as_fd(), PollFlags::POLLIN),
                PollFd::new(stop.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(_) => break,
            }
            if fds[1].revents().is_some_and(|r| !r.is_empty()) {
                break;
            }
            if fds[0].revents().is_none_or(|r| r.is_empty()) {
                continue;
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            };
            let mut st = p.st.lock();
            st.ring.write(&buf[..n]);
            if let Some((_, c)) = &st.conn
                && write_frame(c, DATA, &buf[..n]).is_err()
            {
                st.conn = None;
            }
        }
        drop(reader);
        p.master.lock().take();
        let code = match child.wait() {
            Ok(status) if status.signal().is_none() => status.exit_code() as i32,
            _ => -1,
        };
        let told = {
            let mut st = p.st.lock();
            st.exited = Some(code);
            st.conn
                .as_ref()
                .is_some_and(|(_, c)| write_frame(c, EXIT, &code.to_le_bytes()).is_ok())
        };
        if told || p.closing.load(Ordering::SeqCst) {
            self.ptys.lock().remove(&p.id);
        }
    }
}

// ---- the controller's side ----

/// A PTY handed over by the owner. `master` is `None` when it already exited.
pub(crate) struct Attached {
    pub pid: i32,
    pub master: Option<FileDescriptor>,
    pub replay: Vec<u8>,
    pub stream: UnixStream,
    /// Why the memory cap asked for is not applied.
    pub note: String,
}

/// Talks to the owner of `dir`, starting `exe --pty-owner dir` when there is none.
#[derive(Clone)]
pub(crate) struct Client {
    dir: PathBuf,
    exe: Option<PathBuf>,
}

impl Client {
    pub fn new(dir: &Path, exe: Option<PathBuf>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            exe,
        }
    }

    fn connect(&self) -> io::Result<UnixStream> {
        UnixStream::connect(file(&self.dir, "sock"))
    }

    fn connect_or_start(&self) -> io::Result<UnixStream> {
        if let Ok(s) = self.connect() {
            return Ok(s);
        }
        let Some(exe) = &self.exe else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no pty owner runs"));
        };
        let deadline = Instant::now() + START_WAIT;
        let mut scoped = crate::scope::user_manager().is_ok();
        let mut child = self.start(exe, scoped)?;
        loop {
            std::thread::sleep(Duration::from_millis(20));
            if let Ok(s) = self.connect() {
                std::thread::spawn(move || child.wait());
                return Ok(s);
            }
            if Instant::now() >= deadline {
                std::thread::spawn(move || child.wait());
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "pty owner did not start",
                ));
            }
            // An owner that was leaving when this one started, or a scope systemd refused.
            if let Ok(Some(status)) = child.try_wait() {
                if scoped && !status.success() {
                    tracing::warn!(
                        "terminal: systemd-run did not start the pty owner ({status}); it shares recur-host's service now and ends with it"
                    );
                    scoped = false;
                }
                child = self.start(exe, scoped)?;
            }
        }
    }

    /// On Linux the owner leaves recur-host's service in a scope of its own, so stopping the
    /// service (which ends its whole cgroup) does not end the terminals.
    fn start(&self, exe: &Path, scoped: bool) -> io::Result<std::process::Child> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.dir.join("pty-owner.log"))?;
        let mut cmd = if scoped {
            let mut c = Command::new("systemd-run");
            c.args(["--user", "--scope", "--quiet", "--collect", "--"]);
            c.arg(exe);
            c
        } else {
            Command::new(exe)
        };
        cmd.arg(FLAG)
            .arg(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
    }

    fn ask(
        &self,
        s: &UnixStream,
        mut req: Request,
        seed: &[u8],
    ) -> io::Result<(Reply, Option<FileDescriptor>)> {
        req.v = PROTOCOL;
        req.token = std::fs::read_to_string(file(&self.dir, "token"))?;
        req.seed = seed.len();
        send_msg(s, &req, None)?;
        (&*s).write_all(seed)?;
        let (reply, fd) = recv_msg::<Reply>(s)?;
        if !reply.error.is_empty() {
            return Err(io::Error::other(format!("pty owner: {}", reply.error)));
        }
        Ok((reply, fd))
    }

    /// The owner's PTYs. Starts no owner.
    pub fn list(&self) -> io::Result<Vec<Listed>> {
        let Ok(s) = self.connect() else {
            return Ok(Vec::new());
        };
        let (reply, _) = self.ask(
            &s,
            Request {
                op: "list".into(),
                ..Request::default()
            },
            &[],
        )?;
        Ok(reply.sessions)
    }

    pub fn spawn(&self, req: Request, seed: &[u8]) -> io::Result<Attached> {
        let s = self.connect_or_start()?;
        self.handover(
            s,
            Request {
                op: "spawn".into(),
                ..req
            },
            seed,
        )
    }

    pub fn attach(&self, id: &str) -> io::Result<Attached> {
        let s = self.connect()?;
        self.handover(
            s,
            Request {
                op: "attach".into(),
                id: id.into(),
                ..Request::default()
            },
            &[],
        )
    }

    fn handover(&self, s: UnixStream, req: Request, seed: &[u8]) -> io::Result<Attached> {
        let (reply, master) = self.ask(&s, req, seed)?;
        if reply.replay > MAX_MSG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay too large",
            ));
        }
        let mut replay = vec![0; reply.replay];
        (&s).read_exact(&mut replay)?;
        Ok(Attached {
            pid: reply.pid,
            master,
            replay,
            stream: s,
            note: reply.note,
        })
    }
}
