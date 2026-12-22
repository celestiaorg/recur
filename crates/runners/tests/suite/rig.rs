//! What the real tests need: Linux binaries, containers of their own, and a client.
//!
//! They are ignored. With `RECUR_TEST_LINUX` a folder whose `v1` and `v2` each hold a Linux
//! `recur-host` and `recur-cli` for this machine's architecture, built with `RECUR_VERSION`
//! `X.Y.Z+test.1` and `X.Y.Z+test.2`, X.Y.Z being the workspace's:
//!
//! `cargo nextest run -p recur-runners --run-ignored only --no-capture`
//!
//! Every container, network and volume they make is removed again, and has the label
//! `build.recur.test=runners` or that of a Manager of the test's own.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_remote::{PROTOCOL, Router, RouterOptions};
use recur_runners::{Artifact, Runner};
use recur_services::api::GLOBAL_TERMINALS;
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use recur_store::TokenVault;

pub const LABEL: &str = "build.recur.test=runners";

pub fn version(n: u32) -> String {
    format!("{}+test.{n}", env!("CARGO_PKG_VERSION"))
}

pub fn binaries(n: u32) -> PathBuf {
    let dir = std::env::var_os("RECUR_TEST_LINUX").expect("RECUR_TEST_LINUX");
    PathBuf::from(dir).join(format!("v{n}"))
}

pub fn linux(n: u32) -> Artifact {
    Artifact::local(&binaries(n), &version(n), PROTOCOL).expect("artifact")
}

pub fn run(cmd: &mut Command) -> Output {
    cmd.stdin(Stdio::null()).output().expect("spawned")
}

pub fn docker(args: &[&str]) -> String {
    let out = run(Command::new("docker").args(args));
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A container that is gone when the test is.
pub struct Container(pub String);

impl Container {
    pub fn start(image: &str, args: &[&str]) -> Self {
        let mut all = vec!["run", "-d", "--label", LABEL];
        all.extend(args);
        all.push(image);
        Self(docker(&all))
    }

    pub fn sh(&self, script: &str) -> Output {
        run(Command::new("docker").args(["exec", &self.0, "sh", "-c", script]))
    }

    pub fn out(&self, script: &str) -> String {
        let out = self.sh(script);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        run(Command::new("docker").args(["rm", "-f", "-v", &self.0]));
    }
}

/// Builds an image of the tests, which stays as a cache for the next run:
/// `docker image rm $(docker image ls -q --filter label=build.recur.test=runners)` removes them.
pub fn image(name: &str, dockerfile: &str) -> String {
    use std::io::Write as _;
    let tag = format!("recur-runners-test-{name}");
    let mut child = Command::new("docker")
        .args(["build", "-q", "--label", LABEL, "-t", &tag, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("docker build");
    let mut pipe = child.stdin.take().expect("pipe");
    pipe.write_all(dockerfile.as_bytes()).expect("dockerfile");
    drop(pipe);
    assert!(child.wait().expect("built").success());
    tag
}

/// A desktop's router over a fake local machine, with one runner added.
pub struct Desk {
    _dir: tempfile::TempDir,
    process: Option<tokio::runtime::Runtime>,
    pub services: Services,
    pub key: String,
}

impl Desk {
    pub async fn with(runner: &Runner) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let tokens = TokenVault::new(dir.path(), false);
        tokens
            .set(&runner.machine, Some(runner.token.expose()))
            .expect("token");
        let saved = serde_json::json!([{
            "id": runner.machine, "name": "Box", "target": runner.address, "device": "",
        }]);
        std::fs::write(dir.path().join("machines.json"), saved.to_string()).expect("saved");
        let process = tokio::runtime::Runtime::new().expect("runtime");
        let (_, services) = Router::start(
            Fake::fresh(Overrides::default()).services(),
            process.handle(),
            RouterOptions {
                data_dir: dir.path().to_owned(),
                tokens: Arc::new(tokens),
                machine_id: None,
                device_name: "Test".into(),
            },
        );
        let key = services.machines.list()[0].key.clone();
        let desk = Self {
            _dir: dir,
            process: Some(process),
            services,
            key,
        };
        desk.connected().await;
        desk
    }

    pub fn online(&self) -> bool {
        self.services.machines.list()[0].connected()
    }

    pub async fn connected(&self) {
        let end = Instant::now() + Duration::from_secs(60);
        while !self.online() {
            let state = &self.services.machines.list()[0].state;
            assert!(Instant::now() < end, "never connected: {state:?}");
            self.services.machines.retry(&self.key);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Lists its projects and runs `command` in a terminal of the machine until `want` shows.
    pub async fn terminal(&self, command: &str, want: &str) -> String {
        let s = self.services.machines.services(&self.key).expect("machine");
        s.projects.list_projects().await.expect("projects");
        let mut events = s.subscribe();
        let here = format!("{}~{GLOBAL_TERMINALS}", self.key);
        let t = s.terminal.open_terminal(&here, 200, 24).await;
        let id = t.expect("terminal").id;
        let replay = s.terminal.attach_terminal(&id).await.expect("attach");
        let mut seen = STANDARD.decode(replay).expect("base64");
        let line = format!("{command}\n");
        s.terminal.write_terminal(&id, &line).await.expect("write");
        let read = async {
            while !String::from_utf8_lossy(&seen).contains(want) {
                match events.recv().await {
                    Some(AppEvent::Term(recur_term::Event::Data { id: from, data, .. }))
                        if from == id =>
                    {
                        let n = data.len() as i64;
                        seen.extend(data);
                        s.terminal.ack_terminal(&id, n).await.expect("ack");
                    }
                    Some(_) => {}
                    None => panic!("events ended"),
                }
            }
        };
        let read = tokio::time::timeout(Duration::from_secs(90), read).await;
        let seen = String::from_utf8_lossy(&seen).into_owned();
        assert!(read.is_ok(), "{command}: {seen}");
        s.terminal.close_terminal(&id).await.expect("close");
        seen
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        if let Some(p) = self.process.take() {
            p.shutdown_background();
        }
    }
}

pub fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
