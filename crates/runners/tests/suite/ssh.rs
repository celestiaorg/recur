//! Installing over a real ssh, into containers that run sshd (`rig`), and on macOS onto this
//! machine through a private sshd in a sandbox.

#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use recur_remote::PROTOCOL;
use recur_runners::ssh::{
    Action, Options, Plan, ServiceKind, SshError, SshName, install, plan, probe, uninstall,
    uninstall_changes,
};
use recur_runners::{Artifact, Runner};

use crate::rig::{Container, Desk, binaries, image, linux, run, until, version};

/// `ssh` on PATH that has the test's config only. Each test is a process of its own (nextest).
pub struct Client {
    pub dir: tempfile::TempDir,
}

impl Client {
    #[allow(unsafe_code)]
    pub fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("rs").tempdir_in("/tmp");
        let dir = dir.expect("tempdir");
        let out = run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(dir.path().join("key")));
        assert!(out.status.success(), "{out:?}");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).expect("bin");
        let config = dir.path().join("config");
        recur_exec::write_executable(
            bin.join("ssh"),
            format!(
                "#!/bin/sh\nexec /usr/bin/ssh -F {} \"$@\"\n",
                config.display()
            ),
            0o755,
        )
        .expect("ssh");
        let path = std::env::var("PATH").expect("PATH");
        // SAFETY: before any other thread of this process.
        unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };
        Self { dir }
    }

    pub fn at(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    /// `box` is `user` at `port` of this machine, whose key is `host_key`.
    pub fn config(&self, user: &str, port: &str, host_key: &str) {
        std::fs::write(
            self.at("known_hosts"),
            format!("[127.0.0.1]:{port} {host_key}\n"),
        )
        .expect("known");
        std::fs::write(
            self.at("config"),
            format!(
                "Host *\nUserKnownHostsFile {}\nGlobalKnownHostsFile /dev/null\n\
                 StrictHostKeyChecking yes\nIdentityFile {}\nIdentitiesOnly yes\n\
                 IdentityAgent none\nHost box\nHostName 127.0.0.1\nPort {port}\nUser {user}\n",
                self.at("known_hosts"),
                self.at("key"),
            ),
        )
        .expect("config");
    }

    /// Lets `user` of `c` in and points `box` at it.
    pub fn enter(&self, c: &Container, user: &str) -> SshName {
        let key = std::fs::read_to_string(self.at("key.pub")).expect("key");
        let set = c.sh(&format!(
            "home=$(getent passwd {user} | cut -d: -f6); mkdir -p $home/.ssh; \
             echo '{}' > $home/.ssh/authorized_keys; chown -R {user} $home/.ssh; \
             chmod 700 $home/.ssh; chmod 600 $home/.ssh/authorized_keys",
            key.trim()
        ));
        assert!(set.status.success(), "{set:?}");
        let mut host_key = String::new();
        until("host key", 30, || {
            host_key = c.out("cat /etc/ssh/ssh_host_ed25519_key.pub");
            !host_key.is_empty()
        });
        let at = crate::rig::docker(&["port", &c.0, "22/tcp"]);
        let port = at.lines().next().and_then(|l| l.rsplit(':').next());
        self.config(user, port.expect("port"), &host_key);
        let name = SshName::parse("box").expect("name");
        until("sshd", 30, || {
            run(Command::new("ssh").args(["-o", "BatchMode=yes", "box", "true"]))
                .status
                .success()
        });
        name
    }
}

const SSHD: &[&str] = &["-p", "127.0.0.1::22"];
const END: &str = "RUN ssh-keygen -A && mkdir -p /run/sshd && (useradd -m -s /bin/bash me || adduser -D me) && \
     (echo 'me:*' | chpasswd -e || true)\nCMD [\"/usr/sbin/sshd\", \"-D\", \"-e\"]\n";

fn bare() -> String {
    image(
        "debian-bare",
        &format!(
            "FROM debian:trixie-slim\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server\n{END}"
        ),
    )
}

const NEEDS: &str = "git ca-certificates libjavascriptcoregtk-6.0-1 procps curl";

fn ready() -> String {
    image(
        "debian-ready",
        &format!(
            "FROM debian:trixie-slim\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server {NEEDS}\n{END}"
        ),
    )
}

async fn do_install(
    name: &SshName,
    plan: &Plan,
    a: &Artifact,
) -> Result<(Runner, ServiceKind), SshError> {
    let options = Options {
        device: "Manager".into(),
        ..Options::default()
    };
    install(name, plan, a, &options, &|s| println!("  {s}")).await
}

fn took(what: &str, from: Instant) {
    println!("TIME {what}: {:.1} s", from.elapsed().as_secs_f64());
}

/// A bare container as root: packages, host and pairing, then a terminal through the router.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn from_a_bare_machine_to_a_terminal() {
    let client = Client::new();
    let c = Container::start(&bare(), SSHD);
    let name = client.enter(&c, "root");
    let a = linux(1);

    let t = Instant::now();
    let p = probe(&name).await.unwrap();
    took("probe", t);
    println!("{p:#?}");
    let pl = plan(&p, &a, false).unwrap();
    println!("{}", pl.changes.join("\n"));
    assert!(pl.changes[0].contains("libjavascriptcoregtk-6.0-1"));
    // Nothing was changed by looking.
    assert_eq!(c.out("ls -A /root | tr '\\n' ' '"), ".bashrc .profile .ssh");

    let t = Instant::now();
    let (runner, service) = do_install(&name, &pl, &a).await.unwrap();
    took("install on a bare Debian as root, packages included", t);
    assert_eq!(service, ServiceKind::Detached);
    assert!(pl.notes.join("").contains("won't start again"));
    assert_eq!(runner.address, "ssh://box");
    let desk = Desk::with(&runner).await;
    let seen = desk.terminal("echo at-$(hostname)", "at-").await;
    assert!(!seen.is_empty());

    // Modes, and nothing secret left behind.
    let modes = c.out("stat -c '%a %n' /root/.local/share/recur-host /root/.local/share/recur-host/*/recur-host /root/.config/Recur");
    println!("{modes}");
    assert!(modes.lines().all(|l| l.starts_with("700 ")), "{modes}");
    let args = c.out("cat /proc/*/cmdline | tr '\\0' ' '");
    assert!(!args.contains(runner.token.expose()), "{args}");
    assert_eq!(
        c.out(&format!(
            "grep -rl {} / --include='*' -s --exclude-dir=proc --exclude-dir=sys | head -1",
            runner.token.expose()
        )),
        ""
    );
    assert!(!c.out("cat /root/.bash_history").contains("pair"));

    // Again: nothing to do but pair.
    let t = Instant::now();
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &a, false).unwrap();
    assert_eq!(pl.action, Action::Pair);
    let (again, _) = do_install(&name, &pl, &a).await.unwrap();
    took("probe, plan and pair with a host that runs", t);
    assert_eq!(again.machine, runner.machine);
    assert_ne!(again.token, runner.token);

    println!("{}", uninstall_changes(&p, false).join("\n"));
    uninstall(&name, false, false).await.unwrap();
    assert_eq!(c.out("pgrep recur-host || ls /root/.local/share"), "");
    assert_eq!(
        c.out("ls /root/.config/Recur/remote.json"),
        "/root/.config/Recur/remote.json"
    );
    // It keeps who it was, and data goes only when asked.
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &a, false).unwrap();
    let t = Instant::now();
    let (back, _) = do_install(&name, &pl, &a).await.unwrap();
    took("install where the packages are", t);
    assert_eq!(back.machine, runner.machine);
    uninstall(&name, true, false).await.unwrap();
    assert_eq!(c.out("ls -A /root/.config"), "");
}

/// A user without root: what is missing is said and nothing is changed.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn without_root_what_is_missing_is_said() {
    let client = Client::new();
    let c = Container::start(&bare(), SSHD);
    let name = client.enter(&c, "me");
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &linux(1), false).unwrap();
    let blocked = pl.blocked.clone().unwrap();
    println!("{blocked}");
    let e = do_install(&name, &pl, &linux(1)).await.unwrap_err();
    assert_eq!(e.to_string(), blocked);
    assert_eq!(
        c.out("ls -A /home/me | grep -v '^.bash\\|.profile\\|.ssh'"),
        ""
    );
    // The command it names is right.
    let command = blocked.split_once("sudo ").unwrap().1;
    let done = c.sh(command);
    assert!(done.status.success(), "{done:?}");
    let p = probe(&name).await.unwrap();
    assert!(p.missing.is_empty(), "{:?}", p.missing);
    let pl = plan(&p, &linux(1), false).unwrap();
    let (runner, _) = do_install(&name, &pl, &linux(1)).await.unwrap();
    Desk::with(&runner).await.terminal("whoami", "me").await;
}

/// A host on disk that says it is `version` and does nothing else.
fn broken(version: &str) -> Artifact {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && echo {version} && exit 0\necho broken on purpose >&2\nexit 1\n"
    );
    recur_exec::write_executable(dir.path().join("recur-host"), script, 0o755).unwrap();
    std::fs::copy(binaries(2).join("recur-cli"), dir.path().join("recur-cli")).unwrap();
    Artifact::local(dir.path(), version, PROTOCOL).unwrap()
}

#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn an_update_waits_rolls_back_and_goes_through() {
    let client = Client::new();
    let c = Container::start(&ready(), SSHD);
    let name = client.enter(&c, "me");
    let (one, two) = (linux(1), linux(2));
    let p = probe(&name).await.unwrap();
    let (runner, _) = do_install(&name, &plan(&p, &one, false).unwrap(), &one)
        .await
        .unwrap();
    let desk = Desk::with(&runner).await;
    c.out("echo mark > /home/me/.config/Recur/mark");

    // One that does not start: the old one is put back, with its database.
    let bad = broken(concat!(env!("CARGO_PKG_VERSION"), "+test.3"));
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &bad, false).unwrap();
    assert_eq!(pl.action, Action::Update { from: version(1) });
    let t = Instant::now();
    let e = do_install(&name, &pl, &bad).await.unwrap_err();
    took("an update that is rolled back", t);
    println!("{e}");
    assert!(matches!(e, SshError::RolledBack(_)), "{e:?}");
    assert_eq!(
        probe(&name).await.unwrap().host.unwrap().version,
        version(1)
    );
    desk.connected().await;

    // One that cannot run at all is found before anything stops.
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), "not a program").unwrap();
    }
    let junk = Artifact::local(
        dir.path(),
        concat!(env!("CARGO_PKG_VERSION"), "+test.4"),
        PROTOCOL,
    )
    .unwrap();
    let pl = plan(&p, &junk, false).unwrap();
    let e = do_install(&name, &pl, &junk).await.unwrap_err();
    assert!(e.to_string().contains("won't run there"), "{e}");
    assert!(desk.online());

    let pl = plan(&p, &two, false).unwrap();
    let t = Instant::now();
    let (updated, _) = do_install(&name, &pl, &two).await.unwrap();
    took("an update", t);
    assert_eq!(updated.machine, runner.machine);
    assert_eq!(
        probe(&name).await.unwrap().host.unwrap().version,
        version(2)
    );
    desk.connected().await;
    // The last one stays for going back; others go.
    let left = c.out("ls /home/me/.local/share/recur-host | tr '\\n' ' '");
    assert_eq!(left, format!("{} {} current", version(1), version(2)));
    let old = probe(&name).await.unwrap();
    assert_eq!(plan(&old, &two, false).unwrap().action, Action::Pair);

    // Killed, it starts again by itself.
    c.out("pkill -9 -x recur-host");
    tokio::time::sleep(Duration::from_secs(7)).await;
    desk.connected().await;
    // Stopped, it does not, and installing again starts it.
    c.out("su me -c '/home/me/.local/share/recur-host/current/recur-cli host stop'");
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(c.out("pgrep -x recur-host"), "");
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &two, false).unwrap();
    assert_eq!(pl.action, Action::Start);
    let t = Instant::now();
    do_install(&name, &pl, &two).await.unwrap();
    took("a start", t);
}

/// `ssh`'s bytes to the other side at 10 MB a second.
const SLOW: &str = "
import os, socket, sys, threading, time
s = socket.create_connection((sys.argv[1], int(sys.argv[2])))
def up():
    while d := os.read(0, 100000):
        s.sendall(d)
        time.sleep(len(d) / 1e7)
    s.shutdown(1)
threading.Thread(target=up, daemon=True).start()
while d := s.recv(65536):
    os.write(1, d)
os._exit(0)
";

/// The connection ends in the middle of the copy, the disk is full, another install runs.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn a_broken_install_is_done_again() {
    let client = Client::new();
    let mut args = SSHD.to_vec();
    args.extend(["--tmpfs", "/small:size=40m,mode=1777"]);
    let c = Container::start(&ready(), &args);
    let name = client.enter(&c, "me");
    let a = linux(1);
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &a, false).unwrap();

    // 10 MB a second: the copy takes about 3.
    let fast = std::fs::read_to_string(client.at("config")).unwrap();
    let relay = client.at("relay.py");
    std::fs::write(&relay, SLOW).unwrap();
    std::fs::write(
        client.at("config"),
        format!("{fast}ProxyCommand python3 {relay} %h %p\n"),
    )
    .unwrap();
    for (after, what) in [(0.7, "early"), (2.0, "in the copy"), (3.6, "late")] {
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(after));
            let found = run(Command::new("pgrep").args(["-f", "ClearAllForwardings=yes -- box"]));
            for pid in String::from_utf8_lossy(&found.stdout).lines() {
                run(Command::new("kill").args(["-9", pid]));
            }
        });
        let e = do_install(&name, &pl, &a).await;
        killer.join().unwrap();
        println!("{what}: {:?}", e.as_ref().err());
        let state = c.out("ls -A /home/me/.local/share/recur-host 2>/dev/null | tr '\\n' ' '");
        println!("  left: {state}");
        // What is named by `current` is whole.
        let ok = c.sh("d=/home/me/.local/share/recur-host; [ ! -e $d/current ] || $d/current/recur-host --version");
        assert!(ok.status.success());
    }
    std::fs::write(client.at("config"), fast).unwrap();
    until("no install runs", 90, || {
        c.out("pgrep -f '[d]d bs=1'").is_empty()
    });
    let p = probe(&name).await.unwrap();
    let (runner, _) = do_install(&name, &plan(&p, &a, false).unwrap(), &a)
        .await
        .unwrap();
    Desk::with(&runner).await;
    let left = c.out("ls -A /home/me/.local/share/recur-host | tr '\\n' ' '");
    assert_eq!(left, format!("{} current", version(1)));

    // Two at once: one of them is told to wait.
    let two = linux(2);
    let p = probe(&name).await.unwrap();
    let pl = plan(&p, &two, false).unwrap();
    let (x, y) = tokio::join!(do_install(&name, &pl, &two), do_install(&name, &pl, &two));
    assert!(
        matches!(
            (&x, &y),
            (Ok(_), Err(SshError::Locked)) | (Err(SshError::Locked), Ok(_))
        ),
        "{x:?} {y:?}"
    );
    // A lock whose process is gone does not hold.
    c.out(
        "su me -c 'cd /home/me/.local/share/recur-host && mkdir .lock && echo 999999 > .lock/pid'",
    );
    c.out("su me -c '/home/me/.local/share/recur-host/current/recur-cli host stop'");
    let p = probe(&name).await.unwrap();
    do_install(&name, &plan(&p, &two, false).unwrap(), &two)
        .await
        .unwrap();

    // No room: nothing is switched.
    uninstall(&name, true, true).await.unwrap();
    c.out("rm -rf /home/me/.local/share; mkdir -p /home/me/.local; ln -s /small /home/me/.local/share; head -c 30m /dev/zero > /small/fill");
    let p = probe(&name).await.unwrap();
    let e = do_install(&name, &plan(&p, &a, false).unwrap(), &a)
        .await
        .unwrap_err();
    println!("full: {e}");
    assert_eq!(c.out("ls -A /small/recur-host"), "");
}

#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn other_systems() {
    let client = Client::new();
    let fedora = image(
        "fedora",
        &format!(
            "FROM fedora:latest\nRUN dnf install -y openssh-server util-linux >/dev/null\n{END}"
        ),
    );
    let ubuntu = image(
        "ubuntu",
        &format!(
            "FROM ubuntu:24.04\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server\n{END}"
        ),
    );
    for img in [fedora, ubuntu] {
        let c = Container::start(&img, SSHD);
        let name = client.enter(&c, "root");
        let p = probe(&name).await.unwrap();
        println!("{}: {:?}", p.name, p.missing);
        let pl = plan(&p, &linux(1), false).unwrap();
        let t = Instant::now();
        let (runner, _) = do_install(&name, &pl, &linux(1)).await.unwrap();
        took(&format!("install on {}", p.name), t);
        Desk::with(&runner).await.terminal("id -un", "root").await;
    }
    let alpine = image(
        "alpine",
        &format!("FROM alpine:latest\nRUN apk add openssh\n{END}"),
    );
    let old = image(
        "debian12",
        &format!(
            "FROM debian:bookworm-slim\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server\n{END}"
        ),
    );
    for (img, want) in [(alpine, "no glibc"), (old, "glibc 2.36")] {
        let c = Container::start(&img, SSHD);
        let name = client.enter(&c, "root");
        let p = probe(&name).await.unwrap();
        let e = plan(&p, &linux(1), false).unwrap_err();
        println!("{e}");
        assert!(
            matches!(e, SshError::Unsupported(_)) && e.to_string().contains(want),
            "{e}"
        );
    }
}

/// systemd as PID 1 with a user's manager.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn as_a_systemd_user_service() {
    let client = Client::new();
    let img = image(
        "debian-systemd",
        &format!(
            "FROM debian:trixie-slim\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server systemd systemd-sysv dbus dbus-user-session libpam-systemd polkitd {NEEDS}\n\
             RUN ssh-keygen -A && useradd -m -s /bin/bash me && echo 'me:*' | chpasswd -e && systemctl enable ssh\nCMD [\"/sbin/init\"]\n"
        ),
    );
    let mut args = SSHD.to_vec();
    args.extend([
        "--privileged",
        "--cgroupns=private",
        "--tmpfs",
        "/run",
        "--tmpfs",
        "/tmp",
    ]);
    let c = Container::start(&img, &args);
    let name = client.enter(&c, "me");
    let p = probe(&name).await.unwrap();
    println!("{p:#?}");
    assert!(p.systemd && p.user_systemd && !p.linger);
    let a = linux(1);
    let pl = plan(&p, &a, false).unwrap();
    assert_eq!(pl.service, ServiceKind::Systemd);
    // Where the user may not turn lingering on, it runs detached and says so.
    c.out("chmod 0 /usr/bin/loginctl");
    let (runner, service) = do_install(&name, &pl, &a).await.unwrap();
    assert_eq!(service, ServiceKind::Detached);
    Desk::with(&runner).await;
    c.out("chmod 755 /usr/bin/loginctl; loginctl enable-linger me");
    let two = linux(2);
    let p = probe(&name).await.unwrap();
    assert!(p.linger);
    let pl = plan(&p, &two, false).unwrap();
    let (runner, service) = do_install(&name, &pl, &two).await.unwrap();
    assert_eq!(service, ServiceKind::Systemd);
    let desk = Desk::with(&runner).await;
    desk.terminal("echo in-$(hostname)", "in-").await;
    let unit = c.out("cat /home/me/.config/systemd/user/recur-host.service");
    assert!(unit.contains("/current/recur-host"), "{unit}");

    // It comes back after a restart of the machine.
    let t = Instant::now();
    crate::rig::docker(&["restart", &c.0]);
    let name = client.enter(&c, "me");
    until("up", 60, || !c.out("pgrep -x recur-host").is_empty());
    took("a restart of the machine", t);
    let p = probe(&name).await.unwrap();
    assert_eq!(p.host.unwrap().version, version(2));
    uninstall(&name, false, false).await.unwrap();
    assert_eq!(
        c.out("pgrep -x recur-host; ls /home/me/.config/systemd/user/*.service"),
        ""
    );
}

/// What a probe of something that is no machine says.
#[tokio::test]
#[ignore = "Docker"]
async fn what_cannot_be_reached_says_why() {
    let client = Client::new();
    let c = Container::start(&ready(), SSHD);
    let name = client.enter(&c, "me");
    c.out("rm /home/me/.ssh/authorized_keys");
    let e = probe(&name).await.unwrap_err();
    assert!(
        matches!(&e, SshError::Connection(m) if m.contains("Permission denied")),
        "{e:?}"
    );
    std::fs::write(client.at("known_hosts"), "").unwrap();
    let e = probe(&name).await.unwrap_err();
    assert!(
        matches!(&e, SshError::Connection(m) if m.contains("verification failed")),
        "{e:?}"
    );
    drop(c);
    let e = probe(&name).await.unwrap_err();
    assert!(matches!(&e, SshError::Connection(_)), "{e:?}");
    // A login shell that is no POSIX shell, and one that talks.
    let c = Container::start(&ready(), SSHD);
    c.out("apt-get install -y csh fish >/dev/null 2>&1; apt-get update >/dev/null; apt-get install -y --no-install-recommends csh fish");
    let name = client.enter(&c, "me");
    for shell in ["/bin/csh", "/usr/bin/fish"] {
        c.out(&format!("usermod -s {shell} me"));
        let p = probe(&name).await.unwrap();
        assert_eq!(p.user, "me", "{shell}");
    }
    c.out("usermod -s /bin/bash me; echo 'echo RECUR:os=Plan9; echo hello' > /home/me/.bashrc");
    let p = probe(&name).await.unwrap();
    assert_eq!(p.os, "linux");
    c.out("usermod -s /usr/sbin/nologin me");
    let e = probe(&name).await.unwrap_err();
    assert!(matches!(e, SshError::Unsupported(_)), "{e:?}");
}

/// A private sshd of this machine, whose sessions run `force` alone. Nothing of the operator's is
/// read or changed.
#[cfg(target_os = "macos")]
pub struct Sshd {
    child: std::process::Child,
    pub dir: PathBuf,
}

#[cfg(target_os = "macos")]
impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "macos")]
impl Sshd {
    /// `force` gets the session's environment; its own is empty.
    pub fn start(client: &Client, force: impl Fn(&Path) -> String) -> Self {
        let dir = client.dir.path().canonicalize().expect("dir");
        let home = dir.join("home");
        std::fs::create_dir(&home).expect("home");
        let keygen = run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(dir.join("host")));
        assert!(keygen.status.success());
        let script = format!("#!/bin/sh\n{}\n", force(&dir));
        recur_exec::write_executable(dir.join("force"), script, 0o755).expect("force");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("port")
            .port();
        let d = dir.display();
        let config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/key.pub\n\
             PidFile none\nUsePAM no\nStrictModes no\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPermitUserRC no\nForceCommand {d}/force\n\
             SetEnv HOME={d}/home ZDOTDIR={d}/home\n"
        );
        std::fs::write(dir.join("sshd_config"), config).expect("config");
        let child = Command::new("/usr/sbin/sshd")
            .env_clear()
            .env("HOME", &home)
            .args(["-D", "-e", "-f"])
            .arg(dir.join("sshd_config"))
            .stderr(std::fs::File::create(dir.join("sshd.log")).expect("log"))
            .spawn()
            .expect("sshd");
        let me = run(Command::new("id").arg("-un"));
        let key = std::fs::read_to_string(dir.join("host.pub")).expect("key");
        let me = String::from_utf8_lossy(&me.stdout).trim().to_owned();
        client.config(&me, &port.to_string(), &key);
        until("sshd", 20, || {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        Self { child, dir }
    }
}

/// This machine, confined to a temp home; no service is installed.
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "macOS; builds the host"]
async fn a_mac() {
    const SANDBOX: &str = r#"(version 1)(allow default)
(allow process-exec (literal "/bin/ps") (with no-sandbox))
(deny mach-lookup (global-name "com.apple.SecurityServer") (global-name "com.apple.securityd.xpc"))
(deny file-read-data file-write* (regex #"^/Users/[^/]+/(\.claude|\.codex|\.ssh|\.aws|\.gnupg|\.netrc|\.config|\.local|\.recur|Library/Keychains|Library/LaunchAgents|Library/Application Support/(Recur|Claude))"))"#;
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug");
    let host = target.canonicalize().unwrap();
    let client = Client::new();
    let sshd = Sshd::start(&client, |d| {
        std::fs::write(d.join("sandbox.sb"), SANDBOX).unwrap();
        let d = d.display();
        format!(
            "exec /usr/bin/sandbox-exec -f {d}/sandbox.sb /usr/bin/env -i HOME={d}/home USER=me \
             TMPDIR={d} SHELL=/bin/sh PATH=/usr/bin:/bin RECUR_DATA_DIR={d}/data \
             RECUR_WORKTREES_DIR={d}/worktrees /bin/sh -c \"$SSH_ORIGINAL_COMMAND\""
        )
    });
    let (name, home) = (SshName::parse("box").unwrap(), sshd.dir.join("home"));

    let p = probe(&name).await.unwrap();
    println!("{p:#?}");
    assert_eq!(PathBuf::from(&p.home), home);
    let out = run(Command::new(host.join("recur-host")).arg("--version"));
    let a = Artifact::local(&host, String::from_utf8_lossy(&out.stdout).trim(), PROTOCOL).unwrap();
    // The plan names the service; it is not used here.
    let service = plan(&p, &a, false).unwrap().service;
    println!("service would be {service:?}");
    let pl = plan(&p, &a, true).unwrap();
    println!("{}", pl.changes.join("\n"));
    let t = Instant::now();
    let (runner, kind) = do_install(&name, &pl, &a).await.unwrap();
    took("install on this Mac (debug build)", t);
    assert_eq!(kind, ServiceKind::Detached);
    let desk = Desk::with(&runner).await;
    desk.terminal("echo home-$HOME", &format!("home-{}", home.display()))
        .await;
    uninstall(&name, true, true).await.unwrap();
    assert!(!sshd.dir.join("data").exists());
}

/// A machine that can downloads the archive itself; `curl` there is a stand-in, since only
/// releases have an address.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn a_machine_downloads_it_itself() {
    let c = Container::start(&ready(), &[]);
    let a = linux(1);
    let archive = a.file().await.unwrap();
    crate::rig::docker(&[
        "cp",
        &archive.display().to_string(),
        &format!("{}:/host.tar.gz", c.0),
    ]);
    c.out("chmod 644 /host.tar.gz; printf '#!/bin/sh\necho \"$@\" >> /tmp/curl\ncase $* in *https://ok/x) ;; *) exit 22;; esac\nwhile [ \"$1\" != -o ]; do shift; done; cp /host.tar.gz \"$2\"\n' > /usr/local/bin/curl; chmod 755 /usr/local/bin/curl");
    let right = c.out("sha512sum < /host.tar.gz | cut -d ' ' -f 1");
    let wrong = "0".repeat(128);
    let put = |sha: &str, url: &str| {
        let script = format!(
            "version='{}' sha512={sha} url={url} port=7391 service=detached force= packages=\n{}",
            version(1),
            include_str!("../../src/ssh/install.sh")
        );
        std::fs::write("/tmp/recur-install-test.sh", script).unwrap();
        crate::rig::docker(&[
            "cp",
            "/tmp/recur-install-test.sh",
            &format!("{}:/i.sh", c.0),
        ]);
        let _ = std::fs::remove_file("/tmp/recur-install-test.sh");
        c.out("chmod 644 /i.sh; su me -c 'sh /i.sh < /dev/null'")
    };
    for (sha, url) in [(&*wrong, "https://ok/x"), (&*right, "https://gone/x")] {
        assert!(put(sha, url).contains("RECUR:failed=fetch"));
        assert_eq!(c.out("ls -A /home/me/.local/share/recur-host"), "");
    }
    let said = put(&right, "https://ok/x");
    assert!(
        said.contains("RECUR:put=fetched") && said.contains("RECUR:status={"),
        "{said}"
    );
    assert!(
        c.out("cat /tmp/curl")
            .lines()
            .all(|l| l.contains("--proto =https --proto-redir =https"))
    );
    assert!(put(&right, "https://ok/x").contains("RECUR:put=already"));
}
