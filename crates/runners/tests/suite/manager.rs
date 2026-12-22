//! Adding, updating and taking off a machine through a Manager: the Manager in one container,
//! the machine with sshd in another, the app here. How to run it is in `rig`.

use std::time::Duration;

use recur_remote::{Router, RouterOptions};
use recur_runners::ssh::SshName;
use recur_services::api::{GLOBAL_TERMINALS, HostJob};
use recur_services::fake::{Fake, Overrides};
use recur_services::{Services, machines::Machine};
use recur_store::TokenVault;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::rig::{Container, LABEL, binaries, docker, image, until, version};

const DATA: &str = "/root/.config/Recur";

fn images() -> (String, String) {
    const NEEDS: &str = "git ca-certificates libjavascriptcoregtk-6.0-1 procps curl";
    let both = |name: &str, more: &str, end: &str| {
        image(
            name,
            &format!(
                "FROM debian:trixie-slim\nRUN apt-get update && apt-get install -y --no-install-recommends {NEEDS} {more}\n{end}"
            ),
        )
    };
    let machine = both(
        "manager-machine",
        "openssh-server perl-base",
        "RUN ssh-keygen -A && mkdir -p /run/sshd && useradd -m -s /bin/bash me && (echo 'me:*' | chpasswd -e)\nCMD [\"/usr/sbin/sshd\", \"-D\", \"-e\"]\n",
    );
    let manager = both(
        "manager",
        "openssh-client",
        "CMD [\"sleep\", \"infinity\"]\n",
    );
    (machine, manager)
}

struct Network(String);

impl Drop for Network {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &self.0])
            .output();
    }
}

struct Manager(Container);

impl Manager {
    /// Puts version `n` on it, as what runs and as what it installs, and starts it.
    fn run(&self, n: u32) {
        let from = binaries(n);
        let arch = self.0.out("dpkg --print-architecture");
        self.0.out(&format!(
            "/opt/recur/recur-cli host stop; mkdir -p /opt/recur /artifacts/linux-{arch}"
        ));
        for f in ["recur-host", "recur-cli"] {
            let file = from.join(f).display().to_string();
            docker(&["cp", &file, &format!("{}:/opt/recur/{f}", self.0.0)]);
            self.0
                .out(&format!("cp /opt/recur/{f} /artifacts/linux-{arch}/{f}"));
        }
        docker(&[
            "exec",
            "-d",
            "-e",
            "RECUR_HOST_ARTIFACTS=/artifacts",
            &self.0.0,
            "sh",
            "-c",
            "exec /opt/recur/recur-host --listen 0.0.0.0:7391 --allow-unencrypted >>/tmp/host.log 2>&1",
        ]);
        until("the Manager", 60, || {
            let status = self.0.out("/opt/recur/recur-cli host status --json");
            status.contains(&version(n))
        });
    }

    fn cli(&self, args: &str) -> std::process::Output {
        self.0.sh(&format!("/opt/recur/recur-cli host {args}"))
    }
}

struct App {
    _dir: tempfile::TempDir,
    _process: Option<tokio::runtime::Runtime>,
    s: Services,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(p) = self._process.take() {
            p.shutdown_background();
        }
    }
}

impl App {
    async fn with(manager: &Manager) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let process = tokio::runtime::Runtime::new().expect("runtime");
        let (_, s) = Router::start(
            Fake::fresh(Overrides::default()).services(),
            process.handle(),
            RouterOptions {
                data_dir: dir.path().to_owned(),
                tokens: std::sync::Arc::new(TokenVault::new(dir.path(), false)),
                machine_id: None,
                device_name: "Laptop".into(),
            },
        );
        let pair = manager.cli("pair --json");
        let pair: serde_json::Value = serde_json::from_slice(&pair.stdout).expect("code");
        let at = docker(&["port", &manager.0.0, "7391/tcp"]);
        let port = at.lines().next().and_then(|l| l.rsplit(':').next());
        let target = format!("ws://127.0.0.1:{}", port.expect("port"));
        let code = pair["code"].as_str().expect("code").to_owned();
        let set = s.machines.set_manager(&target, &code, false).await;
        set.expect("manager");
        let app = Self {
            _dir: dir,
            _process: Some(process),
            s,
        };
        app.connected(0).await;
        app
    }

    async fn connected(&self, i: usize) -> Machine {
        let end = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let all = self.s.machines.list();
            if let Some(m) = all.get(i).filter(|m| m.connected()) {
                return m.clone();
            }
            assert!(std::time::Instant::now() < end, "never connected: {all:?}");
            all.iter().for_each(|m| self.s.machines.retry(&m.key));
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn ended(&self, id: &str) -> HostJob {
        let end = std::time::Instant::now() + Duration::from_secs(180);
        let mut said = String::new();
        loop {
            let jobs = self.s.manager.host_jobs().await.unwrap_or_default();
            let j = jobs.into_iter().find(|j| j.id == id).unwrap_or_default();
            if j.step != said {
                println!("  {}", j.step);
                said.clone_from(&j.step);
            }
            if j.done || !j.error.is_empty() {
                return j;
            }
            assert!(std::time::Instant::now() < end, "never ended: {j:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A server on the machine, in a terminal of a workspace there, at localhost here.
async fn a_port(app: &App, key: &str, c: &Container) {
    c.out("su me -c 'cd && git init -q -b main repo && cd repo && git -c user.name=t -c user.email=t@e commit -q --allow-empty -m one'");
    let there = app.s.machines.services(key).expect("machine");
    let p = recur_domain::Project {
        name: "Demo".into(),
        repo_path: "/home/me/repo".into(),
        base_branch: "main".into(),
        ..Default::default()
    };
    let p = there.projects.add_project(&p).await.expect("project");
    let ws = app
        .s
        .workspaces
        .create_workspace(&p.id, "ports", "main", "agent", "", "", None)
        .await
        .expect("workspace");
    let mut ws = ws;
    for _ in 0..300 {
        ws = app
            .s
            .workspaces
            .get_workspace(&ws.id)
            .await
            .expect("workspace");
        if !ws.worktree_path.is_empty() && ws.phase != "creating" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_ne!(ws.id, GLOBAL_TERMINALS);
    let t = app.s.terminal.open_terminal(&ws.id, 80, 24).await;
    let id = t.expect("terminal").id;
    let line = "perl -MIO::Socket::INET -e '$s=IO::Socket::INET->new(LocalAddr=>\"127.0.0.1\",LocalPort=>4567,Listen=>5,ReuseAddr=>1) or die; while($c=$s->accept){$l=<$c>;print $c \"from-there $l\";close $c}'\n";
    app.s
        .terminal
        .write_terminal(&id, line)
        .await
        .expect("typed");
    let mut found = Vec::new();
    for _ in 0..100 {
        found = app.s.terminal.list_ports(&ws.id).await.expect("ports");
        if found.iter().any(|p| p.port == 4567 && p.process == "perl") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(found.iter().any(|p| p.port == 4567), "{found:?}");
    // Its ssh server listens on that machine too, and is not the workspace's.
    assert!(app.s.machines.forward(&ws.id, 22).await.is_err());
    let f = app.s.machines.forward(&ws.id, 4567).await.expect("forward");
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", f.local))
        .await
        .expect("here");
    let _ = tcp.write_all(b"to you\n").await;
    let mut got = String::new();
    let _ = tcp.read_to_string(&mut got).await;
    assert_eq!(got, "from-there to you\n");
    app.s.machines.stop_forward(&ws.id, 4567);
    app.s.terminal.close_terminal(&id).await.expect("closed");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn a_machine_is_added_updated_and_taken_off_through_a_manager() {
    let (machine, manager) = images();
    let net = Network(docker(&[
        "network",
        "create",
        "--label",
        LABEL,
        &format!("recur-test-{}", std::process::id()),
    ]));
    let c = Container::start(
        &machine,
        &["--network", &net.0, "--network-alias", "thebox"],
    );
    let m = Manager(Container::start(
        &manager,
        &["--network", &net.0, "-p", "127.0.0.1::7391"],
    ));
    m.0.out("mkdir -p -m 700 /root/.ssh && ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519 && printf 'Host box\\n  HostName thebox\\n  User me\\nHost *.corp\\n' > /root/.ssh/config && chmod 600 /root/.ssh/config");
    m.run(1);
    let app = App::with(&m).await;
    let s = &app.s;

    // ssh in its own words, and what to do: first the host's key, then the user's.
    let e = s
        .manager
        .plan_host("box")
        .await
        .expect_err("unknown")
        .message;
    println!("{e}\n");
    let (said, next) = e.split_once("\n\n").expect("a next step");
    assert!(said.contains("Host key verification failed") && next.ends_with("ssh box"));
    m.0.out("ssh-keyscan thebox 2>/dev/null >> /root/.ssh/known_hosts");
    let e = s
        .manager
        .plan_host("box")
        .await
        .expect_err("no key")
        .message;
    println!("{e}\n");
    assert!(e.contains("Permission denied") && e.contains("ssh-add"));
    let e = s
        .manager
        .plan_host("nowhere.invalid")
        .await
        .expect_err("no host");
    assert!(e.message.contains("can't resolve that host name"), "{e:?}");
    let key = m.0.out("cat /root/.ssh/id_ed25519.pub");
    c.out(&format!("mkdir -p /home/me/.ssh && echo '{key}' > /home/me/.ssh/authorized_keys && chown -R me /home/me/.ssh && chmod 700 /home/me/.ssh && chmod 600 /home/me/.ssh/authorized_keys"));

    let plan = s.manager.plan_host("box").await.expect("plan");
    println!("{}\n{}", plan.changes.join("\n"), plan.notes.join("\n"));
    assert_eq!((&*plan.action, &*plan.version), ("install", &*version(1)));
    assert!(plan.blocked.is_empty(), "{}", plan.blocked);
    s.manager
        .install_host("box", &plan.changes, false)
        .await
        .expect("started");
    let j = app.ended("box").await;
    assert!(j.done, "{j:?}");
    let added = app.connected(1).await;
    assert_eq!((&*added.key, &*added.app), (&*j.machine, &*version(1)));
    assert!(!added.via.is_empty(), "it is the Manager's");
    assert_eq!(SshName::parse("box").expect("name").to_string(), added.ssh);
    a_port(&app, &added.key, &c).await;

    // The Manager is updated; what it has is older now.
    m.run(2);
    app.connected(0).await;
    let mut older = app.connected(1).await;
    until("the Manager's version", 60, || {
        app.s.machines.list()[0].app == version(2)
    });
    older.app = version(1);
    let all = s.machines.list();
    let note = older
        .version_note(&version(2), Some(&all[0]))
        .expect("a note");
    assert!(note.update, "{note:?}");
    let plan = s.manager.plan_host(&added.key).await.expect("plan");
    assert_eq!((&*plan.action, &*plan.from), ("update", &*version(1)));
    assert!(!plan.changes.join("").contains("Pair"));
    let t = std::time::Instant::now();
    s.manager
        .install_host(&added.key, &plan.changes, false)
        .await
        .expect("started");
    let j = app.ended(&added.key).await;
    assert!(j.done, "{j:?}");
    println!("TIME update: {:?}", t.elapsed());
    until("its new version", 60, || {
        let all = app.s.machines.list();
        all.len() == 2 && all[1].connected() && all[1].app == version(2)
    });
    a_port(&app, &added.key, &c).await;

    // Nothing secret is in what the Manager wrote.
    let token = m.0.out(&format!(
        "grep -oE '[0-9a-f]{{64}}' {DATA}/secrets.json | head -1"
    ));
    if !token.is_empty() {
        let logs =
            m.0.out(&format!("cat /tmp/host.log {DATA}/logs/* 2>/dev/null"));
        assert!(!logs.contains(&token));
    }

    let plan = s
        .manager
        .plan_uninstall(&added.key, false)
        .await
        .expect("plan");
    println!("{}\n{}", plan.changes.join("\n"), plan.notes.join("\n"));
    s.manager
        .uninstall_host(&added.key, false, false)
        .await
        .expect("started");
    let j = app.ended(&added.key).await;
    assert!(j.done, "{j:?}");
    until("gone", 30, || app.s.machines.list().len() == 1);
    assert_eq!(c.out("pgrep recur-host; ls /home/me/.local/share"), "");
    assert!(
        !c.out("ls /home/me/.config/Recur/recur.db").is_empty(),
        "kept"
    );

    // Without an app: the same from the Manager's own shell.
    let no = m.cli("add box </dev/null");
    assert!(
        String::from_utf8_lossy(&no.stderr).contains("--yes"),
        "{no:?}"
    );
    assert_eq!(c.out("pgrep recur-host"), "", "nothing without a yes");
    let out = m.cli("add box --yes");
    println!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(out.status.success(), "{out:?}");
    let back = app.connected(1).await;
    assert_eq!(back.key, added.key, "the same machine, with its data");
}
