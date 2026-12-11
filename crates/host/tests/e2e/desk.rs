//! A desktop client: the router over a fake local machine, paired with a host.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use recur_domain::{
    ChatAttachment, ChatItem, CompatibleModel, CompatibleProvider, Project, Workspace,
};
use recur_remote::{Router, RouterOptions};
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use recur_store::TokenVault;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::host::Host;
use crate::model::Model;

pub const PATIENCE: Duration = Duration::from_secs(60);

pub struct Desk {
    pub dir: tempfile::TempDir,
    /// What the desktop's process would be: gone, with its sockets, when the client is.
    process: Option<Runtime>,
    pub services: Services,
    /// The host's id prefix.
    pub key: String,
    log: Arc<Mutex<Vec<AppEvent>>>,
    pub target: String,
}

impl Desk {
    /// Pairs with the host and waits until it is connected.
    pub async fn pair(host: &Host, target: &str) -> Self {
        Self::pair_with(&host.code(), target).await
    }

    pub async fn pair_with(code: &str, target: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let (process, services) = process(dir.path());
        let log = log(&services);
        let m = services.machines.add(target, code).await.expect("added");
        let desk = Self {
            dir,
            process: Some(process),
            services,
            key: m.key,
            log,
            target: target.to_owned(),
        };
        desk.connected().await;
        desk
    }

    /// Pairs with a Manager by a code of it.
    pub async fn managing(target: &str, code: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let (process, services) = process(dir.path());
        let log = log(&services);
        let m = &services.machines;
        let set = m.set_manager(target, code, false).await;
        let key = set.expect("manager").key;
        Self {
            dir,
            process: Some(process),
            services: services.clone(),
            key,
            log,
            target: target.to_owned(),
        }
    }

    /// Pairs with `manager` alone, which is told of `machines`; works on the first.
    pub async fn managed(manager: &Host, addr: &str, machines: &[(&Host, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let (process, services) = process(dir.path());
        let log = log(&services);
        let target = format!("ws://{addr}");
        let m = &services.machines;
        m.set_manager(&target, &manager.code(), false)
            .await
            .expect("manager");
        until("the Manager", || async { m.list()[0].connected() }).await;
        let mut keys = Vec::new();
        for (host, addr) in machines {
            let added = m.add(&format!("ws://{addr}"), &host.code()).await;
            keys.push(added.expect("added").key);
        }
        let desk = Self {
            dir,
            process: Some(process),
            services: services.clone(),
            key: keys[0].clone(),
            log,
            target,
        };
        until("machines", || async {
            let all = desk.services.machines.list();
            all.len() > machines.len() && all.iter().all(|m| m.connected())
        })
        .await;
        desk
    }

    /// Works on another machine.
    pub fn on(&mut self, key: &str) {
        key.clone_into(&mut self.key);
    }

    /// Kills the client and starts it again: its saved machine connects by itself.
    pub async fn relaunch(&mut self) {
        self.die();
        let (process, services) = process(self.dir.path());
        self.log = log(&services);
        (self.process, self.services) = (Some(process), services);
        self.connected().await;
    }

    /// Whether a start without the machine would list a workspace of it.
    pub fn keeps(&self, ws: &str) -> bool {
        let rows = self.dir.path().join(format!("machines/{}.json", self.key));
        std::fs::read_to_string(rows).is_ok_and(|r| r.contains(ws))
    }

    pub fn die(&mut self) {
        if let Some(p) = self.process.take() {
            p.shutdown_background();
        }
    }

    pub async fn connected(&self) {
        until("connected", || async { self.online() }).await;
    }

    pub fn online(&self) -> bool {
        self.state(&self.key)
    }

    pub fn state(&self, key: &str) -> bool {
        let all = self.services.machines.list();
        all.iter().any(|m| m.key == key && m.connected())
    }

    /// The host's services, ids prefixed.
    pub fn machine(&self) -> Services {
        self.services.machines.services(&self.key).expect("machine")
    }

    /// How many events there were: pass it to [`Desk::since`].
    pub fn mark(&self) -> usize {
        self.log.lock().len()
    }

    pub fn since(&self, mark: usize) -> Vec<AppEvent> {
        self.log.lock()[mark..].to_vec()
    }

    /// Waits for an event after `mark` that `f` takes.
    pub async fn wait<T>(&self, mark: usize, what: &str, f: impl Fn(&AppEvent) -> Option<T>) -> T {
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(t) = self.log.lock()[mark..].iter().find_map(&f) {
                return t;
            }
            assert!(Instant::now() < end, "no event: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// [`Desk::wait`] without its granularity.
    pub async fn wait_quickly<T>(&self, mark: usize, f: impl Fn(&AppEvent) -> Option<T>) -> T {
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(t) = self.log.lock()[mark..].iter().find_map(&f) {
                return t;
            }
            assert!(Instant::now() < end, "no event");
            tokio::task::yield_now().await;
        }
    }

    /// Drops the events so far; marks start over.
    pub fn forget(&self) {
        *self.log.lock() = Vec::new();
    }

    /// Turns settings of the host toward the mock model.
    pub async fn use_model(&self, model: &Model, bypass: bool) {
        self.use_model_at(&model.url, bypass).await;
    }

    pub async fn use_model_at(&self, url: &str, bypass: bool) {
        let m = self.machine();
        let mut set = m.settings.get_settings().await.expect("settings");
        set.compatible_providers = vec![CompatibleProvider {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: url.into(),
            api_key: "sk-mock".into(),
            models: vec![CompatibleModel {
                id: "m1".into(),
                label: "M1".into(),
                context_window: 100_000,
                ..Default::default()
            }],
            ..Default::default()
        }];
        for m in [
            &mut set.model_agent,
            &mut set.model_ask,
            &mut set.model_plan,
            &mut set.model_review,
            &mut set.model_loop,
            &mut set.model_workspace_title,
        ] {
            *m = "mock/m1".into();
        }
        set.bypass_permissions = bypass;
        m.settings.set_settings(&set).await.expect("saved");
    }

    pub async fn project(&self, repo: &Path) -> Project {
        self.machine()
            .projects
            .add_project(&Project {
                name: "Demo".into(),
                repo_path: repo.display().to_string(),
                base_branch: "main".into(),
                ..Project::default()
            })
            .await
            .expect("project")
    }

    pub async fn workspace(&self, project: &Project, name: &str) -> Workspace {
        let ws = self
            .services
            .workspaces
            .create_workspace(&project.id, name, "main", "agent", "", "", None)
            .await
            .expect("workspace");
        until("worktree", || async {
            let w = self.services.workspaces.get_workspace(&ws.id).await;
            w.is_ok_and(|w| made(&w))
        })
        .await;
        self.services
            .workspaces
            .get_workspace(&ws.id)
            .await
            .expect("workspace")
    }

    pub fn send(&self, ws: &str, text: &str) -> JoinHandle<recur_services::Result<String>> {
        self.send_as(ws, text, "agent", "", Vec::new())
    }

    pub fn send_as(
        &self,
        ws: &str,
        text: &str,
        mode: &str,
        model: &str,
        attachments: Vec<ChatAttachment>,
    ) -> JoinHandle<recur_services::Result<String>> {
        let process = self.process.as_ref().expect("running");
        let (s, ws, text) = (self.services.clone(), ws.to_owned(), text.to_owned());
        let (mode, model) = (mode.to_owned(), model.to_owned());
        process.spawn(async move {
            s.workspaces
                .send_workspace_message(
                    &ws,
                    "PA",
                    &text,
                    &model,
                    &BTreeMap::new(),
                    &attachments,
                    &mode,
                    "",
                    false,
                )
                .await
        })
    }

    pub async fn items(&self, ws: &str) -> Vec<ChatItem> {
        self.services
            .workspaces
            .workspace_chat_items(ws, "PA")
            .await
            .expect("items")
    }

    /// Waits for the turn to be over, as the views see it.
    pub async fn idle(&self, mark: usize, ws: &str) {
        self.wait(mark, "idle", |e| match e {
            AppEvent::AgentUpdated(a) if a.workspace_id == ws && a.status == "idle" => Some(()),
            _ => None,
        })
        .await;
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.die();
    }
}

pub fn process(dir: &Path) -> (Runtime, Services) {
    let process = Runtime::new().expect("runtime");
    let (_, services) = Router::start(
        Fake::fresh(Overrides::default()).services(),
        process.handle(),
        RouterOptions {
            data_dir: dir.to_owned(),
            tokens: Arc::new(TokenVault::new(dir, false)),
            machine_id: None,
            device_name: "Laptop".into(),
        },
    );
    (process, services)
}

fn log(services: &Services) -> Arc<Mutex<Vec<AppEvent>>> {
    let log: Arc<Mutex<Vec<AppEvent>>> = Arc::default();
    let sink = Arc::clone(&log);
    services.events().forward(move |e| {
        sink.lock().push(e.clone());
        true
    });
    log
}

/// Its worktree is there, and nothing of it is still to come.
pub fn made(w: &Workspace) -> bool {
    w.phase == "editing" && Path::new(&w.worktree_path).join("README.md").exists()
}

pub async fn until<F: Future<Output = bool>>(what: &str, ok: impl Fn() -> F) {
    let end = Instant::now() + PATIENCE;
    while !ok().await {
        assert!(Instant::now() < end, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the client was streamed for a chat.
#[derive(Debug, Default)]
pub struct Stream {
    /// Whole blocks.
    pub text: Vec<String>,
    pub thinking: Vec<String>,
    /// Some text came in parts.
    pub partial: bool,
    pub steps: Vec<String>,
    pub results: Vec<String>,
}

pub fn stream(events: &[AppEvent], ws: &str) -> Stream {
    let mut s = Stream::default();
    let mine = |t: &recur_services::events::SessionTag| t.workspace_id == ws;
    for e in events {
        match e {
            AppEvent::SessionDelta(d) if mine(&d.tag) => {
                if d.done {
                    s.text.push(d.text.clone());
                }
                s.partial |= !d.done;
            }
            AppEvent::SessionThinking(d) if mine(&d.tag) && d.done => {
                s.thinking.extend(d.text.clone());
            }
            AppEvent::SessionStep(d) if mine(&d.tag) => s.steps.push(d.tool.clone()),
            AppEvent::SessionToolResult(d) if mine(&d.tag) => s.results.push(d.result.clone()),
            _ => {}
        }
    }
    s
}
