//! Adding machines over a Manager's ssh, with a stand-in for ssh.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use recur_remote::{APP_VERSION, DeviceKind, Installer, PROTOCOL};
use recur_runners::ssh::{Host as There, Paired, Plan, Probe, ServiceKind, SshError, SshName};
use recur_runners::{Artifact, Runner, Secret};
use recur_services::Services;
use recur_services::api::{HostJob, HostPlan};
use serde_json::json;

use crate::manager::{Setup, machine};
use crate::router::{Client, until_async};
use crate::support::Host;

#[derive(Default)]
struct State {
    probes: usize,
    log: Vec<String>,
    /// The version that runs there.
    runs: Option<String>,
    working: i64,
    refuse: Option<SshError>,
    no_artifact: Option<String>,
    /// The next install ends only when it is cancelled.
    stuck: bool,
    missing: bool,
}

/// Machines reached by `ssh box`, which are a host of this test.
struct Ssh {
    state: Mutex<State>,
    host: Mutex<BTreeMap<String, (String, String, String)>>,
    dir: tempfile::TempDir,
}

impl Ssh {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        for f in ["recur-host", "recur-cli"] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        Arc::new(Self {
            state: Mutex::default(),
            host: Mutex::default(),
            dir,
        })
    }

    /// `box` is `host`.
    async fn is(&self, name: &str, host: &Host) {
        let token = host.token(DeviceKind::Desktop).await;
        let at = format!("ws://{}", host.addr);
        let all = (at, token, host.devices.machine_id());
        self.host.lock().insert(name.into(), all);
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().log)
    }
}

#[async_trait::async_trait]
impl Installer for Ssh {
    async fn probe(&self, ssh: &SshName) -> Result<Probe, SshError> {
        let mut s = self.state.lock();
        s.probes += 1;
        if let Some(e) = s.refuse.take() {
            return Err(e);
        }
        if !self.host.lock().contains_key(&ssh.to_string()) {
            let e = format!("ssh: Could not resolve hostname {ssh}");
            return Err(SshError::Connection(e));
        }
        let mut p = Probe::default();
        (p.os, p.arch) = ("linux".into(), "arm64".into());
        p.name = "Debian GNU/Linux 13 (trixie)".into();
        p.glibc = Some((2, 41));
        (p.home, p.writable) = ("/home/me".into(), true);
        p.data_dir = "/home/me/.config/Recur".into();
        p.user_systemd = true;
        p.linger = true;
        if s.missing {
            p.missing.push(recur_runners::ssh::Need::Git);
        }
        p.host = s.runs.clone().map(|version| There {
            version,
            protocol: PROTOCOL,
            port: Some(7391),
            headless: true,
            running: s.working,
        });
        p.set_installed(s.runs.as_deref());
        Ok(p)
    }

    async fn artifact(&self, _: &str, _: &str) -> Result<Artifact, String> {
        if let Some(e) = self.state.lock().no_artifact.clone() {
            return Err(e);
        }
        Artifact::local(self.dir.path(), APP_VERSION, PROTOCOL)
    }

    async fn apply(
        &self,
        _: &SshName,
        plan: &Plan,
        artifact: &Artifact,
        force: bool,
        progress: &recur_remote::Progress<'_>,
    ) -> Result<ServiceKind, SshError> {
        progress("Copying recur-host there");
        let stuck = {
            let mut s = self.state.lock();
            s.log.push(format!("apply force={force}"));
            if s.working > 0 && !force {
                return Err(SshError::Busy("2 agents are working".into()));
            }
            std::mem::take(&mut s.stuck)
        };
        if stuck {
            std::future::pending::<()>().await;
        }
        assert_eq!(plan.version, artifact.version);
        self.state.lock().runs = Some(artifact.version.clone());
        Ok(plan.service)
    }

    async fn pair(&self, ssh: &SshName, _: &Plan, device: &str) -> Result<Paired, SshError> {
        self.state.lock().log.push(format!("pair {device}"));
        let (address, token, machine) = self.host.lock()[&ssh.to_string()].clone();
        Ok(Paired {
            runner: Runner {
                address,
                token: Secret::new(token),
                machine,
            },
            name: "Box".into(),
            device: "d1".into(),
        })
    }

    async fn uninstall(&self, _: &SshName, erase: bool, force: bool) -> Result<(), SshError> {
        let mut s = self.state.lock();
        s.log.push(format!("uninstall erase={erase} force={force}"));
        s.runs = None;
        Ok(())
    }
}

async fn job(s: &Services, id: &str) -> Option<HostJob> {
    let all = s.manager.host_jobs().await.unwrap();
    all.into_iter().find(|j| j.id == id)
}

async fn ended(s: &Services, id: &str) -> HostJob {
    until_async("ended", || async {
        job(s, id)
            .await
            .is_some_and(|j| j.done || !j.error.is_empty())
    })
    .await;
    job(s, id).await.unwrap()
}

async fn plan(s: &Services, id: &str) -> HostPlan {
    s.manager.plan_host(id).await.unwrap()
}

/// All of it as an app sees it whose Manager is another machine.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_is_added_updated_and_taken_off_through_the_manager() {
    let t = Setup::new().await;
    let ssh = Ssh::new();
    t.router.set_installer(Arc::clone(&ssh) as _);
    let (_f, services) = machine(|_| {});
    let boxed = Host::start(services).await;
    ssh.is("box", &boxed).await;
    let m = &t.app.manager;

    let p = plan(&t.app, "box").await;
    assert_eq!((&*p.action, &*p.version), ("install", APP_VERSION));
    assert_eq!(p.manager, "Laptop", "whose ssh it is");
    assert!(p.system.contains("Debian") && p.blocked.is_empty());
    assert!(p.changes.last().unwrap().starts_with("Pair Laptop."));
    assert_eq!(ssh.log(), [""; 0], "looking changes nothing");

    // Something else than what was agreed to is not done.
    let other = ["Delete everything.".to_owned()];
    m.install_host("box", &other, false).await.unwrap();
    let j = ended(&t.app, "box").await;
    assert!(j.error.contains("different now") && !j.done, "{j:?}");
    assert_eq!(ssh.log(), [""; 0]);

    m.install_host("box", &p.changes, false).await.unwrap();
    let j = ended(&t.app, "box").await;
    assert!(j.done && !j.machine.is_empty(), "{j:?}");
    assert_eq!(ssh.log(), ["apply force=false", "pair Laptop"]);
    let key = j.machine;
    until_async("in the list", || async {
        let all = t.app.machines.list();
        all.iter()
            .any(|m| m.key == key && m.name == "Box" && m.connected())
    })
    .await;
    // Put away.
    m.cancel_host_job("box").await.unwrap();
    assert_eq!(job(&t.app, "box").await, None);

    // Older, with agents at work: waits, until it is forced.
    t.manages.machines.set_ssh(&key, "box").await.unwrap();
    {
        let mut s = ssh.state.lock();
        (s.runs, s.working) = (Some("0.0.1".into()), 2);
    }
    let p = plan(&t.app, &key).await;
    assert_eq!((&*p.action, &*p.from, p.working), ("update", "0.0.1", 2));
    assert!(
        !p.changes.join("").contains("Pair"),
        "it is paired: {:?}",
        p.changes
    );
    m.install_host(&key, &p.changes, false).await.unwrap();
    until_async("waits", || async {
        job(&t.app, &key).await.is_some_and(|j| j.busy)
    })
    .await;
    let twice = m.install_host(&key, &p.changes, false).await;
    assert!(twice.unwrap_err().message.contains("already"));
    m.install_host(&key, &p.changes, true).await.unwrap();
    let j = ended(&t.app, &key).await;
    assert!(j.done, "{j:?}");
    assert_eq!(ssh.log(), ["apply force=false", "apply force=true"]);
    assert_eq!(t.app.machines.list().len(), 4, "the same machine");

    // Taken off, and gone from the lists of everyone.
    let p = m.plan_uninstall(&key, false).await.unwrap();
    assert!(
        p.changes
            .iter()
            .any(|c| c.starts_with("Keep /home/me/.config/Recur"))
    );
    let erase = m.plan_uninstall(&key, true).await.unwrap();
    assert!(
        erase
            .changes
            .iter()
            .any(|c| c.starts_with("Delete /home/me/.config/Recur"))
    );
    m.uninstall_host(&key, false, true).await.unwrap();
    let j = ended(&t.app, &key).await;
    assert!(j.done, "{j:?}");
    assert_eq!(ssh.log(), ["uninstall erase=false force=true"]);
    until_async("gone", || async {
        !t.app.machines.list().iter().any(|m| m.key == key)
    })
    .await;

    let no = m.uninstall_host(&t.km, false, false).await.unwrap_err();
    assert!(!no.message.is_empty(), "never the Manager itself");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_goes_wrong_is_said_with_the_next_step_and_can_be_tried_again() {
    let ssh = Ssh::new();
    let (_f, services) = machine(|_| {});
    let boxed = Host::start(services).await;
    ssh.is("box", &boxed).await;
    let (_l, local) = machine(|_| {});
    let dir = Client::new();
    let (router, app) = dir.start(local);
    router.set_installer(Arc::clone(&ssh) as _);
    let m = &app.manager;

    let said = m.plan_host("nowhere").await.unwrap_err().message;
    let (words, next) = said.split_once("\n\n").unwrap();
    assert!(
        words.contains("Could not resolve") && next.contains("Laptop can't resolve that host name")
    );
    for bad in ["", "-oProxyCommand=x", "a;b", "$(id)"] {
        assert!(m.plan_host(bad).await.is_err(), "{bad}");
    }
    assert_eq!(ssh.state.lock().probes, 1, "a bad name never reaches ssh");

    ssh.state.lock().refuse = Some(SshError::Connection("Host key verification failed.".into()));
    let said = m.plan_host("box").await.unwrap_err().message;
    assert!(said.ends_with("ssh box"), "{said}");

    ssh.state.lock().missing = true;
    let p = plan(&app, "box").await;
    assert!(p.blocked.contains("git"), "{}", p.blocked);
    m.install_host("box", &p.changes, false).await.unwrap();
    let j = ended(&app, "box").await;
    assert!(j.error.contains("git"), "{j:?}");
    assert_eq!(ssh.log(), [""; 0]);
    ssh.state.lock().missing = false;

    ssh.state.lock().no_artifact = Some("This is a development build".into());
    let p = plan(&app, "box").await;
    assert!(p.blocked.contains("development build"));
    ssh.state.lock().no_artifact = None;

    // Cancelled in the middle, and again from the start.
    let p = plan(&app, "box").await;
    ssh.state.lock().stuck = true;
    m.install_host("box", &p.changes, false).await.unwrap();
    until_async("copies", || async {
        job(&app, "box")
            .await
            .is_some_and(|j| j.step.starts_with("Copying"))
    })
    .await;
    m.cancel_host_job("box").await.unwrap();
    let j = ended(&app, "box").await;
    assert!(j.error.starts_with("Cancelled"), "{j:?}");
    assert!(app.machines.list().is_empty());
    let p = plan(&app, "box").await;
    m.install_host("box", &p.changes, false).await.unwrap();
    assert!(ended(&app, "box").await.done);
    until_async("connected", || async {
        app.machines.list().iter().any(|m| m.connected())
    })
    .await;
}

/// A phone, and a device that does not use this machine as its Manager, may not ask for any of it.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_app_that_uses_the_manager_may() {
    let t = Setup::new().await;
    let ssh = Ssh::new();
    t.router.set_installer(Arc::clone(&ssh) as _);
    for (kind, view) in [(DeviceKind::Phone, "all"), (DeviceKind::Desktop, "own")] {
        let token = t.manager.token(kind).await;
        let mut raw = t.manager.raw().await;
        raw.send(json!({
            "type": "hello", "protocol": PROTOCOL, "app": "1", "token": token,
            "client": "c1", "view": view,
        }))
        .await;
        raw.expect("welcome").await;
        let args =
            json!({ "id": "box", "machine": "box", "changes": [], "force": false, "erase": false });
        for (id, method) in [
            "manager.plan_host",
            "manager.install_host",
            "manager.plan_uninstall",
            "manager.uninstall_host",
            "manager.host_jobs",
            "manager.cancel_host_job",
        ]
        .into_iter()
        .enumerate()
        {
            let r = raw.call(id as u64, method, args.clone()).await;
            assert_eq!(r["error"]["code"], "denied", "{method} {view}");
        }
    }
    assert_eq!(ssh.state.lock().probes, 0);
}
