//! A provider whose boxes are machines with real engines in this process. It outlives the Manager.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use parking_lot::Mutex;
use recur_remote::{Devices, Drivers};
use recur_runners::Artifact;
use recur_runners::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Price, Result,
    Sandbox, Source, Spec, State,
};
use recur_services::api::SandboxProvider;

use crate::moves::liar::Lies;
use crate::moves::world::{Node, Turns};

pub struct Box_ {
    pub node: Option<Node>,
    pub state: State,
    pub until: SystemTime,
    pub network: Network,
    /// The rule was open while something of a person's was in it.
    pub exposed: bool,
    pub someones: bool,
    pub files: BTreeMap<String, Vec<u8>>,
    /// Taken over, it says that nothing was ever installed in it.
    pub says_new: bool,
    labels: Vec<(String, String)>,
    /// Its host is the Manager's version.
    pub installed: bool,
    /// Whether its host ran, at each install.
    pub installs: Vec<bool>,
    /// Its host is of a newer Manager.
    pub newer: bool,
    /// Its rule keeps out a package that a host needs.
    pub blocks: bool,
    dir: PathBuf,
}

pub struct Cloud {
    tmp: tempfile::TempDir,
    pub boxes: Mutex<BTreeMap<String, Box_>>,
    /// What boxes may start from, with the files in each.
    pub snapshots: Mutex<BTreeMap<String, Vec<String>>>,
    /// The next call of an operation fails so.
    pub faults: Mutex<VecDeque<(&'static str, Error)>>,
    /// Nothing answers.
    pub down: AtomicBool,
    /// Hosts that start are not reached.
    pub silent: AtomicBool,
    /// Boxes have their Manager run their agents' turns.
    pub agents: AtomicBool,
    /// Their provider runs natively.
    pub native: AtomicBool,
    /// Snapshots take until this is off again.
    pub slow: AtomicBool,
    /// How many lists are still answered, with what there was when they were asked for.
    pub lists: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    pub log: Mutex<Vec<String>>,
    pub turns: Turns,
    pub pace: Arc<Mutex<Duration>>,
    pub lies: Arc<Mutex<Lies>>,
    /// The most that may run; `0` is any.
    pub most: Mutex<usize>,
    /// How a driver of another Manager's boxes is told apart.
    next: Mutex<u32>,
}

pub struct Maker(pub Arc<Cloud>);

struct Fake(Arc<Cloud>);

impl Drivers for Maker {
    fn driver(&self, p: &SandboxProvider, key: &str, _: &str) -> Result<Arc<dyn Driver>> {
        match (p.team.as_str(), key) {
            ("wrong", _) => Err(Error::Auth("no such token".into())),
            _ => Ok(Arc::new(Fake(Arc::clone(&self.0)))),
        }
    }

    fn artifact(
        &self,
        _: &'static str,
    ) -> futures::future::BoxFuture<'_, std::result::Result<Artifact, String>> {
        let dir = self.0.tmp.path().join("host");
        Box::pin(async move { Artifact::local(&dir, "1.0.0", 1) })
    }
}

impl Cloud {
    pub fn new(turns: &Turns) -> Arc<Self> {
        let tmp = tempfile::Builder::new()
            .prefix("cl")
            .tempdir_in("/tmp")
            .unwrap();
        let host = tmp.path().join("host");
        std::fs::create_dir(&host).unwrap();
        for f in ["recur-host", "recur-cli"] {
            std::fs::write(host.join(f), f).unwrap();
        }
        Arc::new(Self {
            tmp,
            boxes: Mutex::default(),
            snapshots: Mutex::default(),
            faults: Mutex::default(),
            down: AtomicBool::new(false),
            silent: AtomicBool::new(false),
            agents: AtomicBool::new(false),
            native: AtomicBool::new(false),
            slow: AtomicBool::new(false),
            lists: Mutex::default(),
            log: Mutex::default(),
            turns: Arc::clone(turns),
            pace: Arc::default(),
            lies: Arc::default(),
            most: Mutex::default(),
            next: Mutex::default(),
        })
    }

    pub fn running(&self) -> Vec<String> {
        let boxes = self.boxes.lock();
        let running = boxes.iter().filter(|(_, b)| b.state == State::Running);
        running.map(|(n, _)| n.clone()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.boxes.lock().keys().cloned().collect()
    }

    pub fn count(&self, what: &str) -> usize {
        self.log
            .lock()
            .iter()
            .filter(|l| l.starts_with(what))
            .count()
    }

    /// It ends as at its time, or when its host is done.
    pub fn stop(&self, name: &str) {
        let node = {
            let mut boxes = self.boxes.lock();
            // Somebody else may have deleted it just now.
            boxes.get_mut(name).and_then(|b| {
                b.state = State::Asleep;
                b.node.take()
            })
        };
        drop(node);
    }

    /// Its host ends as `host stop --if-idle` ends it, and says whether it did.
    fn stop_host(&self, name: &str) -> bool {
        let node = {
            let mut boxes = self.boxes.lock();
            let Some(b) = boxes.get_mut(name) else {
                return true;
            };
            let busy = |n: &Node| n.engine().governor().agents_running() > 0;
            if b.node.as_ref().is_some_and(busy) {
                return false;
            }
            b.node.take()
        };
        drop(node);
        true
    }

    /// The provider loses it, or only its machine.
    pub fn lose(&self, name: &str) {
        // Not a moment there without its host.
        let lost = self.boxes.lock().remove(name);
        drop(lost);
    }

    /// Does something with the host of the one box.
    pub fn with<T>(&self, f: impl FnOnce(&Node) -> T) -> T {
        let boxes = self.boxes.lock();
        let node = boxes.values().find_map(|b| b.node.as_ref());
        f(node.expect("a host runs"))
    }

    /// Whether the Manager reaches the hosts of the boxes.
    pub fn link(&self, on: bool) {
        for b in self.boxes.lock().values_mut() {
            if let Some(n) = &mut b.node {
                n.link(on);
            }
        }
    }

    pub fn file(&self, id: &str, name: &str) -> Option<String> {
        self.with(|n| n.file(id, name))
    }

    fn gate(&self, op: &'static str, id: &str) -> Result<()> {
        self.log.lock().push(format!("{op} {id}"));
        if self.down.load(Ordering::Relaxed) {
            // Not transient, so that a test does not wait for the tries.
            return Err(Error::Transient {
                message: "connection refused".into(),
                retry_after: None,
            });
        }
        let mut faults = self.faults.lock();
        match faults.iter().position(|(o, _)| *o == op) {
            Some(at) => Err(faults.remove(at).unwrap().1),
            None => Ok(()),
        }
    }

    fn expire(&self) {
        let now = SystemTime::now();
        let over: Vec<String> = {
            let boxes = self.boxes.lock();
            let over = boxes
                .iter()
                .filter(|(_, b)| b.state == State::Running && b.until < now);
            over.map(|(n, _)| n.clone()).collect()
        };
        for name in over {
            self.stop(&name);
        }
    }

    /// A box that runs, with nothing in it.
    pub fn add(&self, name: &str, identity: Option<Vec<u8>>) {
        let mut boxes = self.boxes.lock();
        let b = boxes.entry(name.to_owned()).or_insert_with(|| Box_ {
            node: None,
            state: State::Running,
            until: SystemTime::now() + Duration::from_secs(3600),
            network: Network::only(&[]),
            exposed: false,
            someones: false,
            files: BTreeMap::new(),
            says_new: false,
            labels: Vec::new(),
            installed: true,
            installs: Vec::new(),
            newer: false,
            blocks: false,
            dir: self.tmp.path().join(name),
        });
        b.state = State::Running;
        b.files
            .extend(identity.map(|i| (".recur-identity".to_owned(), i)));
    }

    /// Its host, as another provider's box has it. Returns where it is.
    pub fn host(&self, name: &str, identity: Option<Vec<u8>>, quiet: bool) -> String {
        self.add(name, identity);
        self.boot(name, quiet);
        let boxes = self.boxes.lock();
        boxes[name].node.as_ref().unwrap().target()
    }

    fn boot(&self, name: &str, quiet: bool) {
        let (dir, identity) = {
            let mut boxes = self.boxes.lock();
            let b = boxes.get_mut(name).unwrap();
            if b.node.is_some() {
                return;
            }
            let open = b.network.access == Access::Open;
            b.exposed |= open;
            b.someones = true;
            (b.dir.clone(), b.files.remove(".recur-identity"))
        };
        let mut node = Node::bare("box", &dir, &self.turns, &self.pace);
        if let Some(identity) = identity {
            let file = dir.join(".recur-identity");
            std::fs::write(&file, identity).unwrap();
            Devices::provision(&node.dir.join("data"), &file).unwrap();
        }
        node.quiet = quiet;
        node.agents = self.agents.load(Ordering::Relaxed);
        node.native = self.native.load(Ordering::Relaxed);
        node.lies = Arc::clone(&self.lies);
        node.boot();
        if self.silent.load(Ordering::Relaxed) {
            node.link(false);
        }
        // It may be gone by now, and so is its host.
        let mut boxes = self.boxes.lock();
        match boxes.get_mut(name) {
            Some(b) => b.node = Some(node),
            None => {
                drop(boxes);
                drop(node);
            }
        }
    }
}

fn gone(id: &str) -> Error {
    Error::NotFound(format!("no box {id}"))
}

#[async_trait]
impl Driver for Fake {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: false,
            keeps_disk: true,
            max_run: None,
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            wakes_on_dial: false,
            snapshots: true,
            stops_when_done: true,
        }
    }

    async fn check(&self) -> Result<Account> {
        self.0.gate("check", "")?;
        Ok(Account {
            name: "Cloud".into(),
            arch: "arm64",
            running: self.0.running().len(),
            max_running: None,
            prices: vec![
                Price {
                    what: "Active CPU",
                    usd: 0.1,
                    per: "hour",
                },
                Price {
                    what: "Provisioned Memory",
                    usd: 0.02,
                    per: "GB-hour",
                },
            ],
            no_vms: false,
            prices_url: "https://example.com/prices",
        })
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        self.0.gate("create", &spec.name)?;
        let most = *self.0.most.lock();
        if most != 0 && self.0.running().len() >= most && !self.0.names().contains(&spec.name) {
            return Err(Error::quota("too many boxes"));
        }
        let installed = match &spec.source {
            Source::Snapshot(s) => match self.0.snapshots.lock().get(s) {
                Some(_) => true,
                None => return Err(Error::Gone(format!("no snapshot {s}"))),
            },
            _ => false,
        };
        let dir = self.0.tmp.path().join(&spec.name);
        {
            let mut boxes = self.0.boxes.lock();
            let b = boxes.entry(spec.name.clone()).or_insert_with(|| Box_ {
                node: None,
                state: State::Running,
                until: SystemTime::now(),
                network: spec.network.clone(),
                exposed: false,
                someones: false,
                files: BTreeMap::new(),
                says_new: false,
                labels: spec.labels.clone(),
                installed,
                installs: Vec::new(),
                newer: false,
                blocks: false,
                dir,
            });
            b.state = State::Running;
            b.until = SystemTime::now() + spec.max_run;
        }
        self.describe(&spec.name).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        self.0.gate("describe", id)?;
        let cloud = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || cloud.expire())
            .await
            .unwrap();
        let boxes = self.0.boxes.lock();
        let b = boxes.get(id).ok_or_else(|| gone(id))?;
        Ok(Sandbox {
            id: id.to_owned(),
            state: b.state,
            expires: (b.state == State::Running).then_some(b.until),
            labels: b.labels.clone(),
        })
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        self.0.gate("list", "")?;
        let all = {
            let boxes = self.0.boxes.lock();
            let all = boxes.iter().map(|(id, b)| Sandbox {
                id: id.clone(),
                state: b.state,
                expires: None,
                labels: b.labels.clone(),
            });
            all.collect()
        };
        let held = self.0.lists.lock().clone();
        if let Some(held) = held {
            self.0.log.lock().push("held".into());
            held.acquire().await.unwrap().forget();
        }
        Ok(all)
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        self.0.gate("extend", id)?;
        let mut boxes = self.0.boxes.lock();
        let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
        b.until = b.until.max(SystemTime::now() + by);
        Ok(b.until)
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        self.0.gate("sleep", id)?;
        if !self.0.names().iter().any(|n| n == id) {
            return Err(gone(id));
        }
        let (cloud, id) = (Arc::clone(&self.0), id.to_owned());
        tokio::task::spawn_blocking(move || cloud.stop(&id))
            .await
            .unwrap();
        Ok(())
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        self.0.gate("wake", id)?;
        {
            let mut boxes = self.0.boxes.lock();
            let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
            b.state = State::Running;
            b.until = SystemTime::now() + run;
        }
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        self.0.gate("delete", id)?;
        let (cloud, id) = (Arc::clone(&self.0), id.to_owned());
        tokio::task::spawn_blocking(move || {
            let b = cloud.boxes.lock().remove(&id);
            if let Some(b) = b {
                drop(b.node);
                let _ = std::fs::remove_dir_all(&b.dir);
            }
        })
        .await
        .unwrap();
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let boxes = self.0.boxes.lock();
        let b = boxes.get(id).ok_or_else(|| gone(id))?;
        let node = b.node.as_ref();
        let node = node.ok_or_else(|| Error::transient("no host runs"))?;
        Ok(Dial {
            address: node.target(),
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        self.0.gate("network", id)?;
        let mut boxes = self.0.boxes.lock();
        let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
        b.exposed |= b.someones && network.access == Access::Open;
        b.network = network.clone();
        Ok(())
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        self.0.gate("snapshot", id)?;
        while self.0.slow.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let files = {
            let boxes = self.0.boxes.lock();
            let b = boxes.get(id).ok_or_else(|| gone(id))?;
            assert!(!b.someones, "a snapshot of somebody's box");
            b.files.keys().cloned().collect::<Vec<_>>()
        };
        let name = {
            let mut next = self.0.next.lock();
            *next += 1;
            format!("snap{next}")
        };
        self.0.snapshots.lock().insert(name.clone(), files);
        Ok(name)
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        self.0.gate("unsnap", snapshot)?;
        self.0.snapshots.lock().remove(snapshot);
        Ok(())
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        self.0.gate("exec", id)?;
        let s = exec.script;
        let ok = |code: i32| {
            Ok(Output {
                code,
                text: String::new(),
            })
        };
        if s.contains("setsid") {
            let quiet = s.contains("RECUR_SANDBOX_QUIET=1");
            let (cloud, id) = (Arc::clone(&self.0), id.to_owned());
            tokio::task::spawn_blocking(move || cloud.boot(&id, quiet))
                .await
                .unwrap();
            return ok(0);
        }
        let installs = s.contains("tar -xzf .recur-host.tar.gz");
        let mut ran = false;
        if installs {
            ran = self
                .0
                .boxes
                .lock()
                .get(id)
                .is_some_and(|b| b.node.is_some());
            let (cloud, name) = (Arc::clone(&self.0), id.to_owned());
            let stopped = tokio::task::spawn_blocking(move || cloud.stop_host(&name));
            if !stopped.await.unwrap() {
                return Ok(Output {
                    code: 75,
                    text: "1 agents are working".into(),
                });
            }
        }
        let mut boxes = self.0.boxes.lock();
        let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
        if b.state != State::Running {
            return Err(Error::transient(format!("{id} is not running")));
        }
        let asked = s.contains("remote.json") || s.contains("--version") && !s.contains("tar -xzf");
        if b.says_new && asked {
            return ok(1);
        }
        if b.newer && asked && !s.contains("remote.json") {
            return Ok(Output {
                code: 1,
                text: "2.0.0".into(),
            });
        }
        if b.blocks && s.contains("apt-get") {
            return Ok(Output {
                code: 100,
                text: "E: Unable to locate package libjavascriptcoregtk-6.0-1".into(),
            });
        }
        if installs {
            b.installed = true;
            b.installs.push(ran);
        } else if s.contains("rm -rf \"$data\"") {
            b.files.remove(".recur-identity");
        } else if s.contains("remote.json") {
            return ok(i32::from(!b.someones));
        } else if s.contains("--version") && !s.contains("setsid") {
            return ok(i32::from(!b.installed));
        } else if s.contains("git clone -q -b") {
            assert!(b.network.access != Access::Open, "set up behind its rule");
            b.files.insert("prepared".into(), Vec::new());
        }
        ok(0)
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        self.0.gate("put", id)?;
        let mut boxes = self.0.boxes.lock();
        let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
        for f in files {
            assert!(
                b.network.access != Access::Open || id.starts_with("open"),
                "{} before the rule",
                f.path
            );
            b.files.insert(f.path.clone(), f.content.clone());
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        self.0.gate("upload", id)?;
        let bytes = std::fs::read(from).map_err(Error::transient)?;
        let mut boxes = self.0.boxes.lock();
        let b = boxes.get_mut(id).ok_or_else(|| gone(id))?;
        b.files.insert(path.to_owned(), bytes);
        Ok(())
    }
}
