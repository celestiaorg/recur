//! Machines with real engines, in runtimes of their own that can be killed, and a Manager that is
//! one of them.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use recur_agent::testing::ScriptedProvider;
use recur_domain::{Project, Workspace};
use recur_engine::GitSetup;
use recur_remote::{
    BoxAgents, DeviceKind, Devices, Drivers, Limits, Options, PassThrough, Router, RouterOptions,
    Server,
};
use recur_services::api::WorkspaceMove;
use recur_services::app::{AppConfig, AppOptions};
use recur_services::{AppServices, Result, Services};
use recur_store::Store;
use tokio::runtime::Runtime;

use super::liar::{Liar, Lies};
use crate::router::MemoryTokens;
use crate::support::own_addr;

/// Longer than anything waits by itself: a box runs a minute at least, and is given two to be saved
/// in.
pub const PATIENCE: Duration = Duration::from_secs(240);

/// What ran where, as the agents saw it.
pub type Turns = Arc<Mutex<Vec<(String, String)>>>;

struct Up {
    rt: Runtime,
    /// Its agents end with it.
    dead: Arc<AtomicBool>,
    app: Arc<AppServices>,
    store: Arc<Store>,
    local: Services,
    devices: Arc<Devices>,
    server: Option<Server>,
    router: Option<(Arc<Router>, Services)>,
    /// A box's model tunnel.
    model: Option<BoxAgents>,
}

/// The model host of a native provider's fake login.
pub const MODEL_HOST: &str = "api.example.test";
const MODEL_ROUTES: &[recur_agent::Route] = &[recur_agent::Route::signed(
    "POST",
    MODEL_HOST,
    "/v1/messages",
)];

/// One machine.
pub struct Node {
    pub name: &'static str,
    pub key: String,
    pub dir: PathBuf,
    pub repo: PathBuf,
    manager: bool,
    addr: SocketAddr,
    pub tokens: Arc<MemoryTokens>,
    turns: Turns,
    /// How long an agent takes; it ends when this is made shorter.
    pub pace: Arc<Mutex<Duration>>,
    fault: Arc<Mutex<Option<String>>>,
    hit: Arc<tokio::sync::Notify>,
    /// Woken only to be read.
    pub quiet: bool,
    /// A Manager that makes sandboxes.
    pub drivers: Option<Arc<dyn Drivers>>,
    /// A box's agents reach their models through its Manager.
    pub agents: bool,
    /// Its provider runs natively, signed in to [`MODEL_HOST`].
    pub native: bool,
    /// The request of the turn that began last here.
    pub asked: Arc<Mutex<Option<recur_agent::TurnRequest>>>,
    /// What it answers others is not what its engine says.
    pub lies: Arc<Mutex<Lies>>,
    pub limits: Limits,
    up: Option<Up>,
    _tmp: Option<tempfile::TempDir>,
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        // A person's own signs commits with their key.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Has `repo`'s origin be a copy of it, in `dir`, whose main has one commit more (adding `file`),
/// which a clone at `dir/pusher` pushed. Answers that commit.
pub fn origin_moves(repo: &Path, dir: &Path, file: &str) -> String {
    let (bare, pusher) = (dir.join("origin.git"), dir.join("pusher"));
    let path = |p: &Path| p.to_string_lossy().into_owned();
    git(dir, &["clone", "-q", "--bare", &path(repo), &path(&bare)]);
    git(dir, &["clone", "-q", &path(&bare), &path(&pusher)]);
    std::fs::write(pusher.join(file), "from the remote\n").unwrap();
    git(&pusher, &["add", "-A"]);
    git(&pusher, &["commit", "-qm", "The remote moved"]);
    git(&pusher, &["push", "-q", "origin", "HEAD:main"]);
    git(repo, &["remote", "set-url", "origin", &path(&bare)]);
    git(&pusher, &["rev-parse", "HEAD"])
}

impl Node {
    fn new(name: &'static str, manager: bool, n: u8, turns: &Turns) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let id = format!("{n:x}").repeat(32);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let stored = serde_json::json!({ "machineId": id }).to_string();
        std::fs::write(dir.join("data/remote.json"), stored).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        let date = "2026-01-01T00:00:00Z";
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-qm",
                "first",
            ])
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/acme/app"],
        );
        let mut node = Self {
            name,
            key: recur_domain::machine_key(&id).unwrap(),
            dir,
            repo,
            manager,
            addr: own_addr(),
            tokens: Arc::default(),
            turns: Arc::clone(turns),
            pace: Arc::default(),
            fault: Arc::default(),
            hit: Arc::default(),
            quiet: false,
            drivers: None,
            agents: false,
            native: false,
            asked: Arc::default(),
            lies: Arc::default(),
            limits: Limits::default(),
            up: None,
            _tmp: Some(tmp),
        };
        node.boot();
        let repo = node.repo.to_string_lossy().into_owned();
        let s = node.local();
        node.run(async move {
            s.projects
                .add_project(&Project {
                    name: "app".into(),
                    repo_path: repo,
                    base_branch: "main".into(),
                    ..Project::default()
                })
                .await
        })
        .unwrap();
        node
    }

    /// One with nothing on it, in a folder that outlives it. It is not booted.
    pub fn bare(
        name: &'static str,
        dir: &Path,
        turns: &Turns,
        pace: &Arc<Mutex<Duration>>,
    ) -> Self {
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        Self {
            name,
            key: String::new(),
            repo: dir.join("repo"),
            dir,
            manager: false,
            addr: own_addr(),
            tokens: Arc::default(),
            turns: Arc::clone(turns),
            pace: Arc::clone(pace),
            fault: Arc::default(),
            hit: Arc::default(),
            quiet: false,
            drivers: None,
            agents: false,
            native: false,
            asked: Arc::default(),
            lies: Arc::default(),
            limits: Limits::default(),
            up: None,
            _tmp: None,
        }
    }

    /// A machine of its own, with the project.
    pub fn machine(turns: &Turns) -> Self {
        Self::new("alpha", false, 2, turns)
    }

    /// A Manager of its own, which makes sandboxes from its next start on.
    pub fn manager(turns: &Turns) -> Self {
        Self::new("manager", true, 1, turns)
    }

    pub fn engine(&self) -> Arc<recur_engine::Engine> {
        self.up.as_ref().expect("up").app.engine().clone()
    }

    /// Has a workspace of another machine's id, as a machine that lies says.
    pub fn claim(&self, id: &str, title: &str) {
        let up = self.up.as_ref().expect("up");
        let any = up.store.workspaces().into_iter().next().expect("a row");
        let ws = Workspace {
            id: id.to_owned(),
            short: title.to_owned(),
            ..any
        };
        up.store.add_workspace(ws).expect("claimed");
    }

    fn provider(&self, dead: &Arc<AtomicBool>) -> ScriptedProvider {
        let (turns, pace) = (Arc::clone(&self.turns), Arc::clone(&self.pace));
        let (name, dead, asked) = (self.name, Arc::clone(dead), Arc::clone(&self.asked));
        let p = ScriptedProvider::new(vec![]);
        let p = match self.native {
            false => p,
            true => {
                let mut login = recur_agent::testing::FakeLogin::new("fake");
                login.routes = MODEL_ROUTES.to_vec();
                p.login(Arc::new(login))
            }
        };
        p.on_run(move |req| {
            *asked.lock() = Some(req.clone());
            let text = req.prompt.lines().last().unwrap_or_default().to_owned();
            turns.lock().push((name.to_owned(), text.clone()));
            let began = Instant::now();
            tokio::task::block_in_place(|| {
                while began.elapsed() < *pace.lock() && !dead.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            if dead.load(Ordering::SeqCst) {
                return;
            }
            // Written where the agent's tools run: the worktree its context names.
            let wt = req
                .workspace_context
                .lines()
                .find_map(|l| l.strip_prefix("Worktree: "))
                .map_or_else(|| req.worktree.clone(), Into::into);
            let file = wt.join("turns.txt");
            let mut all = std::fs::read_to_string(&file).unwrap_or_default();
            all.push_str(&format!("{text}\n"));
            let _ = std::fs::write(&file, all);
        })
    }

    /// The process starts.
    pub fn boot(&mut self) {
        assert!(self.up.is_none());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .unwrap();
        let data = self.dir.join("data");
        let store = Arc::new(Store::open(&data.join("recur.db")).unwrap());
        let config = AppConfig {
            data_dir: data.clone(),
            home: Some(self.dir.clone()),
            ..AppConfig::under(&self.dir)
        };
        for d in [
            config.worktrees_dir.as_path(),
            Path::new(&config.bundles.user_dir),
            Path::new(&config.bundles.default_dir),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let dead = Arc::<AtomicBool>::default();
        let opts = AppOptions {
            pin: Some(Some(Arc::new(self.provider(&dead)))),
            forges: Some(Vec::new()),
            trackers: Some(Vec::new()),
            git: Some(GitSetup {
                worktree_root: config.worktrees_dir.to_string_lossy().into_owned(),
                ..GitSetup::default()
            }),
            acp_agents: Some(&[]),
        };
        let (st, fault, hit) = (store.clone(), self.fault.clone(), self.hit.clone());
        let (manager, name, tokens) = (self.manager, self.name, self.tokens.clone());
        let id = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(data.join("remote.json")).unwrap(),
        )
        .unwrap()["machineId"]
            .as_str()
            .unwrap()
            .to_owned();
        let addr = self.addr;
        let (quiet, drivers, agents) = (self.quiet, self.drivers.clone(), self.agents);
        let up = rt.block_on(async {
            let app = AppServices::new(st, config, opts).await;
            if quiet {
                app.engine().recover_questions();
            } else {
                app.recover();
                // Not `app.start`, which asks real providers what this person has used.
                let eng = app.engine();
                eng.start_scheduled_prompts().await.unwrap();
                let eng = Arc::clone(eng);
                tokio::spawn(async move { eng.auto_resume().await });
            }
            let (f, h) = (fault.clone(), hit.clone());
            let here = move |p: &str| {
                let is = f.lock().as_deref() == Some(p);
                if is {
                    *f.lock() = None;
                    h.notify_one();
                }
                is
            };
            app.engine().set_fault_hook({
                let here = here.clone();
                move |p| here(p)
            });
            let local = app.services();
            let router = manager.then(|| {
                let (router, services) = Router::start(
                    local.clone(),
                    &tokio::runtime::Handle::current(),
                    RouterOptions {
                        data_dir: data.clone(),
                        tokens,
                        machine_id: Some(id),
                        device_name: name.into(),
                    },
                );
                router.set_fault_hook(here);
                router.set_save_rest(0);
                if let Some(d) = drivers {
                    router.set_sandbox_pace(40, 1000);
                    router.serve_sandboxes(d);
                }
                if agents {
                    router.run_sandbox_agents(app.engine().clone());
                }
                (router, services)
            });
            (app, local, router)
        });
        let (app, local, router) = up;
        let devices = Arc::new(Devices::open(&data).unwrap());
        self.up = Some(Up {
            devices,
            rt,
            dead,
            app,
            store,
            local,
            server: None,
            router,
            model: None,
        });
        self.addr = addr;
        self.link(true);
    }

    /// Whether others reach it.
    pub fn link(&mut self, on: bool) {
        let (data, addr, name) = (self.dir.join("data"), self.addr, self.name);
        let Some(up) = &mut self.up else { return };
        if !on {
            if let Some(s) = up.server.take() {
                up.rt.block_on(s.stop());
            }
            return;
        }
        if up.server.is_some() {
            return;
        }
        let (local, router) = (up.local.clone(), up.router.as_ref().map(|r| r.0.clone()));
        let agents = (self.agents && router.is_none()).then(|| {
            let a = BoxAgents::new(up.app.engine().clone(), 0);
            let away = a.clone();
            a.engine.in_sandbox(Arc::new(move || away.away()));
            a
        });
        up.model = agents.clone();
        let devices = Arc::clone(&up.devices);
        let limits = self.limits.clone();
        let mut served = local.clone();
        served.saves = Arc::new(Liar {
            inner: Arc::clone(&local.saves),
            lies: Arc::clone(&self.lies),
        });
        let server = up.rt.block_on(async move {
            let end = Instant::now() + PATIENCE;
            loop {
                let started = Server::start(
                    served.clone(),
                    Arc::clone(&devices),
                    Arc::new(PassThrough(local.clone())),
                    Options {
                        listen: Some(addr),
                        router: router.clone(),
                        agents: agents.clone(),
                        relay: None,
                        allow_unencrypted: false,
                        name: name.into(),
                        app: "1.2.3".into(),
                        data_dir: data.clone(),
                        limits: limits.clone(),
                    },
                );
                match started.await {
                    Ok(s) => break s,
                    // Another has the port for a moment.
                    Err(e) if Instant::now() < end => {
                        eprintln!("{e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        });
        self.addr = server.addr();
        up.server = Some(server);
    }

    /// As `kill -9`: nothing of it ends in order.
    pub fn kill(&mut self) {
        let Some(up) = self.up.take() else { return };
        up.dead.store(true, Ordering::SeqCst);
        // What its tasks would still write, it does not.
        let _ = up.store.close();
        // Nor what is on its way to a file: the next one of it, or a test, reads that.
        let began = Instant::now();
        up.rt.shutdown_timeout(PATIENCE);
        if began.elapsed() >= PATIENCE {
            eprintln!("{} did not end", self.name);
        }
        *self.fault.lock() = None;
    }

    pub fn up(&self) -> bool {
        self.up.is_some()
    }

    pub fn linked(&self) -> bool {
        self.up.as_ref().is_some_and(|u| u.server.is_some())
    }

    pub fn local(&self) -> Services {
        self.up.as_ref().expect("up").local.clone()
    }

    /// The Manager's services: every machine's.
    pub fn all(&self) -> Services {
        let up = self.up.as_ref().expect("up");
        up.router.as_ref().expect("a Manager").1.clone()
    }

    pub fn run<T: Send + 'static>(&self, f: impl Future<Output = T> + Send + 'static) -> T {
        let up = self.up.as_ref().expect("up");
        let task = up.rt.spawn(f);
        up.rt.block_on(task).expect("joined")
    }

    /// Has the process stop at a point the next time it gets there.
    pub fn stop_at(&self, point: &str) {
        *self.fault.lock() = Some(point.to_owned());
    }

    pub fn stopped(&self) -> bool {
        self.fault.lock().is_none()
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.up.as_ref().expect("up").store)
    }

    /// The port of a box's loopback proxy for its CLIs' model connections.
    pub fn model_port(&self) -> u16 {
        let up = self.up.as_ref().expect("up");
        up.model.as_ref().map_or(0, BoxAgents::model_port)
    }

    pub fn router(&self) -> Arc<Router> {
        let up = self.up.as_ref().expect("up");
        Arc::clone(&up.router.as_ref().expect("a Manager").0)
    }

    /// The newest save the Manager keeps.
    pub fn saved(&self, id: &str) -> recur_engine::saves::store::Saved {
        let up = self.up.as_ref().expect("up");
        let store = up.router.as_ref().expect("a Manager").0.save_store();
        store.unwrap().newest(id).unwrap().expect("a save")
    }

    pub fn row(&self, id: &str) -> Option<Workspace> {
        self.up.as_ref()?.store.workspace(id)
    }

    /// Whether an agent may start on it here.
    pub fn owns(&self, id: &str) -> bool {
        let Some(up) = &self.up else { return false };
        up.store.workspace(id).is_some_and(|w| w.released.is_none())
            && up.app.engine().check_not_released(id).is_ok()
    }

    /// Whether it could be changed at this moment.
    pub fn works(&self, id: &str) -> bool {
        self.owns(id)
            && self
                .up
                .as_ref()
                .is_some_and(|u| u.app.engine().check_owner(id).is_ok())
    }

    pub fn code(&self) -> String {
        let up = self.up.as_ref().expect("up");
        up.devices.new_code(DeviceKind::Desktop).unwrap()
    }

    pub fn target(&self) -> String {
        format!("ws://{}", self.addr)
    }

    pub fn file(&self, id: &str, name: &str) -> Option<String> {
        let w = self.row(id)?;
        std::fs::read_to_string(Path::new(&w.worktree_path).join(name)).ok()
    }

    pub fn workspace(&self, goal: &str) -> Workspace {
        let s = self.local();
        let all = self.run(async move { s.projects.list_projects().await.unwrap() });
        let app = all.iter().find(|p| p.join_key.ends_with("acme/app"));
        self.workspace_of(&app.expect("project").id, goal)
    }

    /// Makes it a child of another.
    pub fn adopt(&self, child: &str, parent: &str) {
        let up = self.up.as_ref().expect("up");
        up.store.update_workspace(child, |w| {
            w.parent_id = parent.to_owned();
            w.fan_out = Some(Default::default());
        });
        self.send(child, "adopted").unwrap();
    }

    pub fn workspace_of(&self, project: &str, goal: &str) -> Workspace {
        let s = self.local();
        let (project, goal) = (project.to_owned(), goal.to_owned());
        let ws = self.run(async move {
            s.workspaces
                .create_workspace(&project, &goal, "main", "agent", "", "", None)
                .await
                .unwrap()
        });
        let made = || {
            self.row(&ws.id).is_some_and(|w| {
                assert_ne!(w.phase, "failed", "{}", w.last_error);
                w.phase == "editing" && Path::new(&w.worktree_path).join(".git").exists()
            })
        };
        until_seen("a worktree", made, || format!("{:?}", self.row(&ws.id)));
        until("created", || {
            self.up
                .as_ref()
                .is_some_and(|u| !u.app.engine().creating_in_flight(&ws.id))
        });
        self.row(&ws.id).expect("row")
    }

    /// One made before ids were permanent.
    pub fn old_workspace(&self, goal: &str) -> Workspace {
        let ws = self.workspace(goal);
        let up = self.up.as_ref().expect("up");
        let old = format!("app.{goal}-one");
        let ws = up.store.rename_workspace(&ws.id, &old).unwrap();
        self.send(&old, "said then").unwrap();
        ws
    }

    pub fn send(&self, id: &str, text: &str) -> Result<String> {
        let (s, id, text) = (self.local(), id.to_owned(), text.to_owned());
        self.run(async move { send(&s, &id, &text).await })
    }

    pub fn spawn<T: Send + 'static>(
        &self,
        f: impl Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        self.up.as_ref().expect("up").rt.spawn(f)
    }
}

pub async fn send(s: &Services, id: &str, text: &str) -> Result<String> {
    let flags = BTreeMap::new();
    s.workspaces
        .send_workspace_message(id, "PA", text, "sonnet", &flags, &[], "agent", "", false)
        .await
}

pub fn until(what: &str, ok: impl FnMut() -> bool) {
    until_seen(what, ok, String::new);
}

/// Says what was last seen when it does not come to pass.
pub fn until_seen(what: &str, mut ok: impl FnMut() -> bool, seen: impl Fn() -> String) {
    let end = Instant::now() + PATIENCE;
    while !ok() {
        assert!(Instant::now() < end, "never: {what} {}", seen());
        std::thread::sleep(Duration::from_millis(15));
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A Manager `m` with machines `a` and `b`, all with the same project.
pub struct World {
    pub m: Node,
    pub a: Node,
    pub b: Node,
    pub turns: Turns,
}

impl World {
    pub fn new() -> Self {
        let turns = Turns::default();
        let m = Node::new("manager", true, 1, &turns);
        let a = Node::new("alpha", false, 2, &turns);
        let b = Node::new("beta", false, 3, &turns);
        let w = Self { m, a, b, turns };
        for n in [&w.a, &w.b] {
            let (s, target, code) = (w.m.all(), n.target(), n.code());
            w.m.run(async move { s.machines.add(&target, &code).await })
                .unwrap();
        }
        w.settled();
        w
    }

    pub fn node(&self, name: &str) -> &Node {
        match name {
            "manager" => &self.m,
            "alpha" => &self.a,
            _ => &self.b,
        }
    }

    pub fn node_mut(&mut self, name: &str) -> &mut Node {
        match name {
            "manager" => &mut self.m,
            "alpha" => &mut self.a,
            _ => &mut self.b,
        }
    }

    pub fn nodes(&self) -> [&Node; 3] {
        [&self.m, &self.a, &self.b]
    }

    /// The Manager is connected to what there is, and all have the project.
    pub fn settled(&self) {
        let linked = self.nodes()[1..].iter().filter(|n| n.linked()).count();
        until("connected", || {
            let list = self.m.all().machines.list();
            list.iter().filter(|m| m.connected()).count() >= linked
        });
        if linked == 2 {
            let s = self.m.all();
            until("one project", || {
                let s2 = s.clone();
                let all = self
                    .m
                    .run(async move { s2.projects.list_projects().await.unwrap() });
                all.len() == 1 && s.machines.project_places(&all[0].id).len() == 3
            });
        }
    }

    pub fn start(&self, id: &str, to: &str, stop: bool) -> Result<String> {
        let (s, id) = (self.m.all(), id.to_owned());
        let key = match to {
            "manager" => String::new(),
            to => self.node(to).key.clone(),
        };
        self.m
            .run(async move { s.manager.move_workspace(&id, &key, stop).await })
    }

    pub fn recover(&self, id: &str, to: &str) -> Result<()> {
        let (s, id) = (self.m.all(), id.to_owned());
        let key = match to {
            "manager" => String::new(),
            to => self.node(to).key.clone(),
        };
        self.m
            .run(async move { s.manager.recover_workspace(&id, &key).await })
    }

    pub fn cancel(&self, id: &str) -> Result<()> {
        let (s, id) = (self.m.all(), id.to_owned());
        self.m.run(async move { s.manager.cancel_move(&id).await })
    }

    pub fn moving(&self, id: &str) -> Option<WorkspaceMove> {
        let all = self.m.all().machines.moves();
        all.into_iter().find(|m| m.workspace_id == id)
    }

    /// Waits until nothing moves, and says what failed.
    pub fn over(&self, id: &str) -> Option<String> {
        let end = Instant::now() + PATIENCE;
        while let Some(m) = self.moving(id).filter(|m| !m.over()) {
            assert!(Instant::now() < end, "it does not end: {m:?}");
            std::thread::sleep(Duration::from_millis(15));
        }
        self.moving(id).map(|m| m.error)
    }

    pub fn owners(&self, id: &str) -> Vec<&'static str> {
        let all = self.nodes().into_iter();
        all.filter(|n| n.owns(id)).map(|n| n.name).collect()
    }

    /// What nothing may lose: the workspace is at `at`, once, and takes work.
    pub fn at(&self, id: &str, at: &str) {
        assert_eq!(self.owners(id), [at], "one owner");
        until("it takes work", || self.node(at).works(id));
        let (s, id2) = (self.m.all(), id.to_owned());
        let want = match at {
            "manager" => None,
            at => Some(self.node(at).key.clone()),
        };
        until("the Manager knows where", || s.machines.place(&id2) == want);
        let listed = self
            .m
            .run(async move { s.workspaces.list_workspaces().await.unwrap() });
        assert_eq!(
            listed.iter().filter(|w| w.id == id).count(),
            1,
            "listed once at {at}, the place is {:?}: {listed:?}",
            s.machines.place(id)
        );
    }

    /// No copy is left but the owner's, nor a hidden import.
    pub fn clean(&self, id: &str, at: &str) {
        until("no copies", || {
            self.nodes()
                .iter()
                .all(|n| n.name == at || n.row(id).is_none())
        });
        until("no imports", || {
            self.nodes()
                .iter()
                .all(|n| !n.dir.join("data/incoming").join(id).exists())
        });
        // Its rows go first, and what is cleared somewhere does not go there meanwhile.
        until("cleared", || {
            let left = std::fs::read_to_string(self.m.dir.join("data/moves/left"));
            !left.is_ok_and(|l| l.contains(id))
        });
    }
}
