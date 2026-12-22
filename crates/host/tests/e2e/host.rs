//! A `recur-host` process on a temp data dir.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use recur_platform::openipc::{self, HostRequest, Request, Response};

/// Everything a process of the tests may not do on macOS: reach past loopback, read a login or
/// another Recur's data, ask the Keychain. `ps` is setuid, which a sandbox cannot run, and the host
/// needs it to find what a crash left behind.
const SANDBOX: &str = r#"(version 1)
(allow default)
(allow process-exec (literal "/bin/ps") (with no-sandbox))
(deny network-outbound)
(allow network-outbound (remote ip "localhost:*"))
(allow network-outbound (remote unix-socket))
(deny network-outbound (literal "/private/var/run/mDNSResponder"))
(deny mach-lookup (global-name "com.apple.SecurityServer") (global-name "com.apple.securityd.xpc"))
(deny file-read-data file-write*
  (regex #"^/Users/[^/]+/(\.claude|\.codex|\.ssh|\.aws|\.gnupg|\.netrc|\.config/gh|Library/Keychains|Library/Application Support/(Recur|Claude))"))
"#;

pub struct Host {
    pub child: Child,
    pub dir: tempfile::TempDir,
    /// The temp dirs are in `dir`; these add to the environment.
    env: Vec<(String, String)>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `program`, in the sandbox where there is one, with only the environment the tests set.
pub fn confined(root: &Path, program: &str, env: &[(String, String)]) -> Command {
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.args(["-p", SANDBOX, program]);
        c
    } else {
        Command::new(program)
    };
    c.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", root.join("home"))
        .env("TMPDIR", root)
        .env("LANG", "en_US.UTF-8")
        .env("USER", "recur-test")
        .env("RECUR_DATA_DIR", root.join("data"))
        .env("RECUR_WORKTREES_DIR", root.join("worktrees"))
        .env("SHELL", "/bin/sh")
        .envs(
            ["AUTHOR", "COMMITTER"]
                .map(|who| (format!("GIT_{who}_NAME"), "t"))
                .into_iter()
                .chain(
                    ["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_EMAIL"), "t@example.com")),
                ),
        )
        // What does not know about the sandbox fails here instead of leaving the machine.
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    c
}

pub fn command(root: &Path, listen: &str, env: &[(String, String)]) -> Command {
    let mut c = confined(root, env!("CARGO_BIN_EXE_recur-host"), env);
    // No relay, so a test reaches no network.
    c.args(["--listen", listen, "--relay", "off"])
        .stdout(Stdio::null())
        .stderr(match std::env::var_os("RECUR_E2E_LOG") {
            Some(_) => Stdio::inherit(),
            None => Stdio::null(),
        });
    c
}

/// Where to listen: below the ports that connections are given, so that it can be had again after
/// a restart, and no other test's while this process lives.
pub fn own_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("recur-test-ports");
    std::fs::create_dir_all(&dir).expect("ports");
    loop {
        let n = std::process::id() * 37 + NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 20_000 + (n % 10_000) as u16;
        let held = std::fs::File::create(dir.join(port.to_string())).expect("port");
        if held.try_lock().is_ok() && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            std::mem::forget(held);
            return port;
        }
    }
}

impl Host {
    pub fn start() -> Self {
        Self::start_with(|_| Vec::new())
    }

    /// Unconfined, as this machine's user with its home, logins and network, on a temp data dir:
    /// a Manager that signs real model requests.
    pub fn start_signed_in(env: Vec<(String, String)>) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("rh")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let mut c = Command::new(env!("CARGO_BIN_EXE_recur-host"));
        c.args([
            "--listen",
            &format!("127.0.0.1:{}", own_port()),
            "--relay",
            "off",
        ])
        .env("RECUR_DATA_DIR", dir.path().join("data"))
        .env("RECUR_WORKTREES_DIR", dir.path().join("worktrees"))
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(match std::env::var_os("RECUR_E2E_LOG") {
            Some(_) => Stdio::inherit(),
            None => Stdio::null(),
        });
        let child = c.spawn().expect("recur-host");
        Self { child, dir, env }
    }

    /// `env` gets the temp dir, whose `home` exists.
    pub fn start_with(env: impl FnOnce(&Path) -> Vec<(String, String)>) -> Self {
        // The socket path must stay under macOS's 104 bytes.
        let dir = tempfile::Builder::new()
            .prefix("rh")
            .tempdir_in("/tmp")
            .expect("tempdir");
        std::fs::create_dir(dir.path().join("home")).expect("home");
        let env = env(dir.path());
        let child = command(dir.path(), &format!("127.0.0.1:{}", own_port()), &env)
            .spawn()
            .expect("recur-host");
        Self { child, dir, env }
    }

    pub fn kill(&mut self) {
        self.child.kill().expect("kill");
        self.child.wait().expect("wait");
    }

    /// The process itself, below the sandbox's, gets a signal.
    pub fn signal(&self, name: &str) {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill")
            .args([&format!("-{name}"), &pid])
            .status();
        assert!(sent.expect("kill").success());
    }

    /// Starts again on the same data dir and address.
    pub fn restart(&mut self, addr: &str) {
        self.child = command(self.dir.path(), addr, &self.env)
            .spawn()
            .expect("restart");
        assert_eq!(self.listen(), addr);
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn code(&self) -> String {
        self.code_for("desktop")
    }

    pub fn code_for(&self, kind: &str) -> String {
        let reply = self
            .ask(HostRequest::Pair { kind: kind.into() })
            .expect("pair");
        let code = reply.host.expect("code")["code"]
            .as_str()
            .map(str::to_owned);
        code.expect("code")
    }

    pub fn ask(&self, req: HostRequest) -> Result<Response, openipc::IpcError> {
        let sock = openipc::sock_path(&self.path("data"));
        openipc::call(
            &sock,
            &Request {
                host: Some(req),
                ..Request::default()
            },
        )
    }

    pub fn listen(&mut self) -> String {
        let until = Instant::now() + Duration::from_secs(120);
        while Instant::now() < until {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("recur-host exited: {status}");
            }
            if let Ok(res) = self.ask(HostRequest::Status)
                && let Some(addr) = res.host.as_ref().and_then(|h| h["listen"].as_str())
            {
                return addr.to_owned();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("recur-host never listened");
    }

    /// A git repository with one commit on `main`.
    pub fn repo(&self, name: &str) -> PathBuf {
        let repo = self.path(name);
        std::fs::create_dir(&repo).expect("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello from the host\n").expect("file");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        repo
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}
