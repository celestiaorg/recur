//! The router over `ssh://` through a real `sshd` of the test's own: run as this user on a
//! loopback port, with its own keys and configs. Nothing reads or writes `~/.ssh`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use recur_services::machines::MachineState;

use crate::desk::{Desk, until};
use crate::kit::Kit;
use crate::model::text;

struct Sshd {
    child: Option<Child>,
    root: PathBuf,
    port: u16,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        self.stop();
    }
}

fn keygen(path: &Path) {
    let _ = std::fs::remove_file(path);
    let out = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .output()
        .expect("ssh-keygen");
    assert!(out.status.success(), "{out:?}");
}

impl Sshd {
    fn start(root: &Path) -> Self {
        let dir = root.join("ssh");
        std::fs::create_dir_all(&dir).expect("dir");
        for key in ["host", "client"] {
            keygen(&dir.join(key));
        }
        let at = |n: &str| dir.join(n).display().to_string();
        let port = crate::host::own_port();
        let sshd = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\n\
             PidFile none\nUsePAM no\nStrictModes no\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPermitUserRC no\nAllowTcpForwarding yes\n",
            at("host"),
            at("client.pub")
        );
        std::fs::write(dir.join("sshd_config"), sshd).expect("config");
        let host_key = std::fs::read_to_string(dir.join("host.pub")).expect("key");
        std::fs::write(
            dir.join("known_hosts"),
            format!("[127.0.0.1]:{port} {host_key}"),
        )
        .expect("known");
        let ssh = format!(
            "Host *\nUserKnownHostsFile {}\nGlobalKnownHostsFile /dev/null\n\
             StrictHostKeyChecking ask\nIdentityFile {}\nIdentitiesOnly yes\nIdentityAgent none\n\
             Host mini\nHostName 127.0.0.1\nPort {port}\nUser {}\n",
            at("known_hosts"),
            at("client"),
            whoami()
        );
        std::fs::write(dir.join("ssh_config"), ssh).expect("config");
        // The `ssh` on PATH: the real one, with the test's config only.
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let wrapper = format!(
            "#!/bin/sh\nexec /usr/bin/ssh -F {} \"$@\"\n",
            at("ssh_config")
        );
        let path = bin.join("ssh");
        std::fs::write(&path, wrapper).expect("wrapper");
        Command::new("chmod")
            .arg("+x")
            .arg(&path)
            .status()
            .expect("chmod");
        let mut me = Self {
            child: None,
            root: root.to_owned(),
            port,
        };
        me.run();
        me
    }

    fn run(&mut self) {
        // Not in the tests' sandbox: it makes one of its own, and those do not nest.
        let mut c = Command::new("/usr/sbin/sshd");
        c.env_clear()
            .env("HOME", self.root.join("home"))
            .arg("-D")
            .arg("-e")
            .arg("-f")
            .arg(self.root.join("ssh/sshd_config"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.root.join("ssh/log")).expect("log"));
        self.child = Some(c.spawn().expect("sshd"));
    }

    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Its sessions outlive the listener.
        for p in pids(&self.root.join("ssh").display().to_string()) {
            let _ = Command::new("kill").args(["-9", &p]).status();
        }
    }
}

fn whoami() -> String {
    let out = Command::new("id").arg("-un").output().expect("id");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn pids(what: &str) -> Vec<String> {
    let out = Command::new("pgrep").args(["-f", what]).output();
    let out = out.expect("pgrep");
    let own = std::process::id().to_string();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|p| *p != own)
        .map(str::to_owned)
        .collect()
}

fn why(desk: &Desk) -> Option<String> {
    match &desk.services.machines.list()[0].state {
        MachineState::Offline(e) | MachineState::Refused(e) => Some(e.clone()),
        _ => None,
    }
}

async fn offline(desk: &Desk) -> String {
    until("offline", || async { why(desk).is_some() }).await;
    why(desk).unwrap_or_default()
}

/// Runs the real test in a process of its own, whose `ssh` is the wrapper.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "sshd may be missing or need root's directories"
)]
fn a_host_over_a_real_ssh() {
    let dir = tempfile::Builder::new().prefix("rs").tempdir_in("/tmp");
    let dir = dir.expect("tempdir");
    let path = std::env::var("PATH").expect("PATH");
    let out = Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "ssh::inner", "--ignored", "--nocapture"])
        .env("PATH", format!("{}/bin:{path}", dir.path().display()))
        .env("RECUR_E2E_SSH", dir.path())
        .output()
        .expect("inner");
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    println!("{said}");
    assert!(out.status.success(), "{err}");
}

#[test]
#[ignore = "run by a_host_over_a_real_ssh"]
fn inner() {
    let root = PathBuf::from(std::env::var("RECUR_E2E_SSH").expect("RECUR_E2E_SSH"));
    std::fs::create_dir_all(root.join("home")).expect("home");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(over_ssh(&root));
}

async fn over_ssh(root: &Path) {
    let mut sshd = Sshd::start(root);
    let s = Kit::Harness.stage(true).await;
    let port = s.addr.rsplit(':').next().expect("port").to_owned();
    let alias = format!("ssh://mini?port={port}");
    let desk = Desk::pair_with(&s.host.code(), &alias).await;

    let ws = desk.workspace(&s.project, "Over ssh").await;
    s.model
        .script("MARK-SSH", vec![vec![text("Over "), text("ssh.")]]);
    let reply = desk.send(&ws.id, "MARK-SSH").await;
    assert_eq!(reply.unwrap().unwrap(), "Over ssh.");

    // The connection's ssh dies; then the server goes away for a while.
    for p in pids(&format!("{}/ssh/ssh_config", root.display())) {
        let _ = Command::new("kill").args(["-9", &p]).status();
    }
    assert_eq!(offline(&desk).await, "the connection to the host was lost");
    desk.connected().await;
    sshd.stop();
    offline(&desk).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    until("refused", || async {
        why(&desk).is_some_and(|e| e.contains("Connection refused"))
    })
    .await;
    sshd.run();
    desk.connected().await;
    assert_eq!(desk.items(&ws.id).await.len(), 3);

    // Another machine answers at that address.
    let (known, mine) = (root.join("ssh/known_hosts"), root.join("ssh/host"));
    let right = std::fs::read_to_string(&known).expect("known");
    sshd.stop();
    keygen(&mine);
    sshd.run();
    let changed = async || {
        until("changed", || async {
            desk.services.machines.retry(&desk.key);
            why(&desk).is_some_and(|e| e.contains("Host key verification failed"))
        })
        .await;
    };
    changed().await;
    // A key nobody has seen: no prompt can be shown, so ssh says what to do.
    std::fs::write(&known, "").expect("known");
    until("unknown", || async {
        desk.services.machines.retry(&desk.key);
        why(&desk).is_some_and(|e| e.contains("verification failed") && !e.contains('@'))
    })
    .await;
    let key = std::fs::read_to_string(root.join("ssh/host.pub")).expect("key");
    assert_ne!(right, key);
    std::fs::write(&known, format!("[127.0.0.1]:{} {key}", sshd.port)).expect("known");
    desk.services.machines.retry(&desk.key);
    desk.connected().await;

    let add = async |target: &str| {
        let m = &desk.services.machines;
        m.add(target, &s.host.code()).await.unwrap_err().message
    };
    let wrong = add(&format!(
        "ssh://nobody-here@127.0.0.1:{}?port={port}",
        sshd.port
    ))
    .await;
    assert!(wrong.contains("Permission denied (publickey"), "{wrong}");
    let nowhere = add("ssh://no-such-host.invalid").await;
    assert!(nowhere.contains("Could not resolve hostname"), "{nowhere}");
    let closed = add("ssh://mini?port=9").await;
    assert!(
        closed.contains("Connection refused") || closed.contains("open failed"),
        "{closed}"
    );
}

/// No `ssh` on PATH.
#[test]
#[ignore = "run by a_machine_without_ssh"]
fn without() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (process, services) = crate::desk::process(dir.path());
    let e = process
        .block_on(services.machines.add("ssh://mini", "CODE"))
        .unwrap_err();
    assert!(e.message.contains("no ssh"), "{e}");
}

#[test]
fn a_machine_without_ssh() {
    let out = Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "ssh::without", "--ignored", "--nocapture"])
        .env("PATH", "/nonexistent")
        .output()
        .expect("inner");
    println!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
