//! One client over the local services and other machines.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use recur_domain::{Workspace, bare_id, machine_of};
use recur_remote::{DeviceKind, METHODS, Router, RouterOptions, Scope, Tokens};
use recur_services::events::{InboxUpdated, Notify};
use recur_services::fake::{Fake, Overrides};
use recur_services::machines::MachineState;
use recur_services::{AppEvent, ErrorKind, EventHub, Services};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::probe::{Probe, drive_all};
use crate::support::{Host, PATIENCE, lists_read, until};

#[derive(Default)]
pub struct MemoryTokens(Mutex<BTreeMap<String, String>>);

impl Tokens for MemoryTokens {
    fn load(&self) -> std::io::Result<BTreeMap<String, String>> {
        Ok(self.0.lock().clone())
    }

    fn set(&self, machine: &str, token: Option<&str>) -> std::io::Result<()> {
        match token {
            Some(t) => self.0.lock().insert(machine.to_owned(), t.to_owned()),
            None => self.0.lock().remove(machine),
        };
        Ok(())
    }
}

/// One client's data dir, which outlives the router.
pub struct Client {
    pub dir: tempfile::TempDir,
    pub tokens: Arc<MemoryTokens>,
}

impl Client {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            tokens: Arc::default(),
        }
    }

    pub fn start(&self, local: Services) -> (Arc<Router>, Services) {
        self.start_as(local, &"f".repeat(32))
    }

    pub fn start_as(&self, local: Services, machine_id: &str) -> (Arc<Router>, Services) {
        Router::start(
            local,
            &tokio::runtime::Handle::current(),
            RouterOptions {
                data_dir: self.dir.path().to_owned(),
                tokens: Arc::clone(&self.tokens) as _,
                machine_id: Some(machine_id.to_owned()),
                device_name: "Laptop".into(),
            },
        )
    }
}

pub async fn add(services: &Services, host: &Host) -> String {
    let code = host.devices.new_code(DeviceKind::Desktop).unwrap();
    let target = format!("ws://{}", host.addr);
    let key = services.machines.add(&target, &code).await.unwrap().key;
    connected(services).await;
    key
}

async fn connected(services: &Services) {
    until("connected", || {
        services.machines.list().iter().all(|m| m.connected())
    })
    .await;
}

pub async fn next(
    rx: &mut UnboundedReceiver<AppEvent>,
    what: impl Fn(&AppEvent) -> bool,
) -> AppEvent {
    let find = async {
        loop {
            let ev = rx.recv().await.unwrap();
            if what(&ev) {
                return ev;
            }
        }
    };
    tokio::time::timeout(PATIENCE, find)
        .await
        .expect("event in time")
}

pub fn fake(overrides: Overrides) -> (Arc<Fake>, Services) {
    let fake = Fake::fresh(overrides);
    let services = fake.services();
    (fake, services)
}

/// Merged lists, and what is told to machines in the background.
fn merges(method: &str) -> bool {
    matches!(
        method,
        "briefing.close_app_chat"
            | "briefing.set_app_chat_focus"
            | "projects.list_scheduled_prompts"
            | "projects.set_project_group"
            | "projects.reorder_projects"
            | "projects.reorder_project_groups"
            | "workspaces.set_workspace_chat_focus"
            | "workspaces.watch_workspace"
            | "workspaces.unwatch_workspace"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_reaches_the_machine_its_ids_name_and_no_other() {
    let there = Arc::new(Probe {
        named: "named+",
        ..Probe::default()
    });
    let here = Arc::<Probe>::default();
    let host = Host::start(Services::new(Arc::clone(&there), EventHub::new())).await;
    let client = Client::new();
    let (_router, services) = client.start(Services::new(Arc::clone(&here), EventHub::new()));
    let key: &'static str = add(&services, &host).await.leak();
    lists_read(&services, &[&host.services]).await;
    let permanent: &'static str = format!("{key}+").leak();
    for drive in [key, "", permanent, "+"] {
        let machine = drive.trim_end_matches('+');
        for (d, m) in drive_all(&services, drive).into_iter().zip(METHODS) {
            here.got.lock().remove(m.name);
            there.got.lock().remove(m.name);
            let result = d.run.await;
            let (at_home, abroad) = (
                here.got.lock().contains_key(m.name),
                there.got.lock().contains_key(m.name),
            );
            // The router's own.
            let own = m.name.starts_with("manager.");
            if own || (merges(m.name) && !machine.is_empty()) {
                assert!(!own || !(at_home || abroad), "{} ran", m.name);
                continue;
            }
            if let Err(e) = &result {
                assert!(
                    e.message.contains("on another machine"),
                    "{}: {}",
                    m.name,
                    e.message
                );
                assert!(!at_home && !abroad, "{} was refused and ran", m.name);
                continue;
            }
            match route(m.name, machine) {
                Where::Here => assert!(at_home, "{} ({machine:?}) did not run here", m.name),
                Where::There => {
                    assert!(abroad, "{} did not reach its machine", m.name);
                    assert!(!at_home, "{} also ran here", m.name);
                }
            }
            if machine.is_empty() && m.scope == Scope::None {
                assert!(!abroad, "{}", m.name);
            }
        }
    }
}

enum Where {
    Here,
    There,
}

/// `methods.txt`, read apart from the build.
fn route(method: &str, machine: &str) -> Where {
    let row = include_str!("../../methods.txt")
        .lines()
        .find(|l| l.split(' ').next() == Some(method))
        .unwrap();
    let route = row.split(' ').nth(2);
    let one_machine = matches!(
        method,
        "assets.fetch_asset"
            | "briefing.send_app_message"
            | "projects.update_project_run_config"
            | "prs.get_commit_diff"
            | "prs.get_pr"
            | "prs.get_pr_commits"
            | "prs.get_pr_files"
            | "terminal.attach_terminal"
            | "terminal.detach_terminal"
            | "workspaces.fetch_working_copy_upstream"
            | "workspaces.merge_workspace"
            | "workspaces.pull_workspace_pr"
            | "workspaces.update_workspace_with_base"
    );
    match route {
        _ if machine.is_empty() => Where::Here,
        Some("local" | "here") => Where::Here,
        Some("custom") if !one_machine => Where::Here,
        _ => Where::There,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_merge_and_outlive_the_connection() {
    let (_h, host_services) = fake(Overrides::default());
    let mut host = Host::start(host_services).await;
    let (_l, local) = fake(Overrides::default());
    let alone = local.workspaces.list_workspaces().await.unwrap();
    let client = Client::new();
    let (router, services) = client.start(local.clone());
    let key = add(&services, &host).await;
    lists_read(&services, &[&host.services]).await;
    let lists = || async {
        let all = services.workspaces.list_workspaces().await.unwrap();
        let (remote, here): (Vec<Workspace>, _) = all
            .into_iter()
            .partition(|w| machine_of(&w.id) == Some(&*key));
        assert_eq!(here, alone, "local rows as without machines");
        remote
    };
    until_async("remote rows", || async { !lists().await.is_empty() }).await;
    let remote = lists().await;
    assert_eq!(remote.len(), alone.len());
    assert!(
        remote
            .iter()
            .all(|w| machine_of(&w.project_id) == Some(&*key))
    );

    let summed = || async {
        let one = local.workspaces.attention_counts().await.unwrap();
        services.workspaces.attention_counts().await.unwrap().unseen == 2 * one.unseen
    };
    until_async("counts", summed).await;
    let counts = services.workspaces.attention_counts().await.unwrap();
    let one = local.workspaces.attention_counts().await.unwrap();
    assert_eq!(counts.unseen, 2 * one.unseen);
    assert_eq!(counts.dock, 2 * one.dock);
    for ws in counts.by_workspace.unwrap_or_default().keys() {
        assert!(machine_of(ws).is_none_or(|m| m == key));
    }

    // A call by id.
    let id = remote[0].id.clone();
    let got = services.workspaces.get_workspace(&id).await.unwrap();
    assert_eq!(got.id, id);
    let project = remote[0].project_id.clone();
    let both = services.code.read_file(&project, "local", "a").await;
    let e = both.unwrap_err();
    assert!(e.message.contains("different machines"), "{}", e.message);
    let e = services
        .code
        .read_file("local", &id, "a")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotThere, "{}", e.message);

    let file = client.dir.path().join(format!("machines/{key}.json"));
    until("rows on disk", || file.exists()).await;

    // Offline: the rows stay, calls fail at once, nothing local changes.
    host.stop().await;
    until("offline", || {
        matches!(services.machines.list()[0].state, MachineState::Offline(_))
    })
    .await;
    assert_eq!(lists().await, remote);
    let dock = services.workspaces.attention_counts().await.unwrap().dock;
    assert_eq!(
        dock, one.dock,
        "an unreachable machine leaves the dock badge"
    );
    services.workspaces.get_workspace(&id).await.unwrap_err();

    // A cold start without the machine still shows them.
    drop(router);
    let (_router, cold) = client.start(local.clone());
    let m = &cold.machines.list()[0];
    assert_eq!((m.key.as_str(), m.name.as_str()), (&*key, "host"));
    let rows = cold.workspaces.list_workspaces().await.unwrap();
    assert_eq!(rows.len(), 2 * alone.len());

    // Back again.
    let mut events = cold.subscribe();
    host.serve().await;
    cold.machines.retry(&key);
    connected(&cold).await;
    // What the views read before the first connection failed, so they read it again.
    next(
        &mut events,
        |e| matches!(e, AppEvent::MachinesChanged(m) if m.missed && m.machine == key),
    )
    .await;
    next(
        &mut events,
        |e| matches!(e, AppEvent::MachinesChanged(m) if m.rows),
    )
    .await;

    cold.machines.rename(&key, "Mini").await.unwrap();
    assert_eq!(cold.machines.list()[0].name, "Mini");
    cold.machines.forget(&key).await.unwrap();
    assert!(cold.machines.list().is_empty());
    assert_eq!(cold.workspaces.list_workspaces().await.unwrap(), alone);
    assert!(client.tokens.0.lock().is_empty());
}

pub async fn until_async<F: Future<Output = bool>>(what: &str, ok: impl Fn() -> F) {
    let end = std::time::Instant::now() + PATIENCE;
    while !ok().await {
        assert!(std::time::Instant::now() < end, "never: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn events_merge_once_with_their_machine() {
    let (host_fake, host_services) = fake(Overrides::default());
    let host = Host::start(host_services.clone()).await;
    let (_l, local) = fake(Overrides::default());
    let client = Client::new();
    let (_router, services) = client.start(local.clone());
    let key = add(&services, &host).await;
    let mut local_events = local.subscribe();
    let mut events = services.subscribe();

    let notify = |t: &str| {
        AppEvent::Notify(Notify {
            title: t.into(),
            target: "chat:W:PA".into(),
            ..Default::default()
        })
    };
    host_services.emit(notify("there"));
    local.emit(notify("here"));
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let AppEvent::Notify(n) = next(&mut events, |e| matches!(e, AppEvent::Notify(_))).await
        else {
            unreachable!()
        };
        seen.push((n.title, n.target));
    }
    seen.sort();
    assert_eq!(
        seen,
        [
            ("here".to_owned(), "chat:W:PA".to_owned()),
            ("there".to_owned(), format!("chat:{key}~W:PA")),
        ]
    );
    // This machine's own clients see only its own events.
    let mut own = 0;
    while let Ok(ev) = local_events.try_recv() {
        if let AppEvent::Notify(n) = ev {
            assert_eq!(n.title, "here");
            own += 1;
        }
    }
    assert_eq!(own, 1);

    // The list is there when its event arrives.
    host_fake.with_seed(|s| {
        s.inbox.push(recur_domain::InboxItem {
            id: "new".into(),
            target: "workspace:W".into(),
            ..Default::default()
        })
    });
    host_services.emit(AppEvent::InboxUpdated(InboxUpdated { unread: Some(1) }));
    next(&mut events, |e| matches!(e, AppEvent::InboxUpdated(_))).await;
    let inbox = services.inbox.get_inbox().await.unwrap();
    let row = inbox.iter().find(|i| bare_id(&i.id) == "new").unwrap();
    assert_eq!(row.target, format!("workspace:{key}~W"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_never_answers_holds_up_nothing() {
    let stuck = Overrides::default()
        .list_workspaces(|_, ()| recur_services::fake::Answer::later(std::future::pending()));
    let (_h, host_services) = fake(stuck);
    let host = Host::start(host_services).await;
    let (_l, local) = fake(Overrides::default());
    let alone = local.workspaces.list_workspaces().await.unwrap();
    let client = Client::new();
    let (_router, services) = client.start(local);
    add(&services, &host).await;
    let list = tokio::time::timeout(PATIENCE, services.workspaces.list_workspaces());
    assert_eq!(list.await.unwrap().unwrap(), alone);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_cannot_take_another_saved_machines_place() {
    let (_h, host_services) = fake(Overrides::default());
    let host = Host::start(host_services.clone()).await;
    let client = Client::new();
    let (_router, services) = client.start(fake(Overrides::default()).1);
    let key = add(&services, &host).await;
    let saved = services.machines.list();
    let id = host.devices.machine_id();
    for claimed in [id.clone(), format!("{}{}", &id[..12], "0".repeat(20))] {
        let other = Host::claiming(host_services.clone(), &claimed).await;
        let code = other.devices.new_code(DeviceKind::Desktop).unwrap();
        let target = format!("ws://{}", other.addr);
        let e = services.machines.add(&target, &code).await.unwrap_err();
        assert!(e.message.contains("already"), "{}", e.message);
    }
    assert_eq!(services.machines.list()[0].target, saved[0].target);
    assert_eq!(client.tokens.load().unwrap().len(), 1);
    assert_eq!(
        add(&services, &host).await,
        key,
        "the same address pairs again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn this_machine_is_not_added_and_one_machine_is_one_row() {
    let (_h, host_services) = fake(Overrides::default());
    let host = Host::start(host_services).await;
    let (_l, local) = fake(Overrides::default());
    let client = Client::new();
    let (_router, services) = client.start(local.clone());
    let first = add(&services, &host).await;
    assert_eq!(add(&services, &host).await, first);
    assert_eq!(services.machines.list().len(), 1);

    let (_router, own) = Router::start(
        local,
        &tokio::runtime::Handle::current(),
        RouterOptions {
            data_dir: tempfile::tempdir().unwrap().path().to_owned(),
            tokens: Arc::<MemoryTokens>::default(),
            machine_id: Some(host.devices.machine_id()),
            device_name: "Laptop".into(),
        },
    );
    let code = host.devices.new_code(DeviceKind::Desktop).unwrap();
    let target = format!("ws://{}", host.addr);
    let e = own.machines.add(&target, &code).await.unwrap_err();
    assert!(e.message.contains("this machine"), "{}", e.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn focus_watch_and_terminals_follow_the_connection() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let logged = |log: &Arc<Mutex<Vec<String>>>| {
        let (a, b, c, d) = (log.clone(), log.clone(), log.clone(), log.clone());
        Overrides::default()
            .set_workspace_chat_focus(move |_, (ws, code)| {
                a.lock().push(format!("focus {ws} {code}"));
                Ok(())
            })
            .watch_workspace(move |_, ws| {
                b.lock().push(format!("watch {ws}"));
                Ok(())
            })
            .attach_terminal(move |_, id| {
                c.lock().push(format!("attach {id}"));
                Ok(String::new())
            })
            .set_chat_ui_occluded(move |_, on| {
                d.lock().push(format!("occluded {on}"));
                Ok(())
            })
    };
    let (_h, host_services) = fake(logged(&log));
    let mut host = Host::start(host_services).await;
    let here: Arc<Mutex<Vec<String>>> = Arc::default();
    let (_l, local) = fake(logged(&here));
    let client = Client::new();
    let (_router, services) = client.start(local);
    let key = add(&services, &host).await;
    let id = |s: &str| format!("{key}~{s}");
    services
        .workspaces
        .set_workspace_chat_focus(&id("W"), "PA")
        .await
        .unwrap();
    services.workspaces.watch_workspace(&id("W")).await.unwrap();
    services.terminal.attach_terminal(&id("t1")).await.unwrap();
    let has = |what: &str| log.lock().iter().any(|l| l == what);
    until("told", || {
        has("focus W PA") && has("watch W") && has("attach t1")
    })
    .await;
    assert_eq!(
        *here.lock(),
        ["focus  ", "watch "],
        "local looks at nothing"
    );

    let mut events = services.subscribe();
    log.lock().clear();
    host.stop().await;
    host.serve().await;
    services.machines.retry(&key);
    until("told again", || has("focus W PA") && has("watch W")).await;
    let again = next(&mut events, |e| {
        matches!(e, AppEvent::Term(recur_term::Event::Detached { .. }))
    })
    .await;
    let AppEvent::Term(e) = again else {
        unreachable!()
    };
    assert_eq!(e.session_id(), id("t1"), "the pane attaches again");

    log.lock().clear();
    services
        .workspaces
        .set_workspace_chat_focus("L", "PA")
        .await
        .unwrap();
    until("cleared there", || has("focus  ")).await;
    assert!(here.lock().contains(&"focus L PA".to_owned()));
}

/// A view polls the router on its own executor, which is no tokio runtime: what the router does
/// itself still runs on its own.
#[test]
fn the_routers_own_calls_need_no_runtime_from_the_caller() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_f, local) = fake(Overrides::default());
    let dir = tempfile::tempdir().unwrap();
    let (_router, services) = Router::start(
        local,
        rt.handle(),
        RouterOptions {
            data_dir: dir.path().to_owned(),
            tokens: Arc::<MemoryTokens>::default(),
            machine_id: Some("m1".into()),
            device_name: "Laptop".into(),
        },
    );
    let provider = recur_services::api::SandboxProvider {
        name: "Docker on this Mac".into(),
        ..Default::default()
    };
    let saved = futures::executor::block_on(services.manager.save_sandbox_provider(&provider, ""));
    assert!(saved.is_ok(), "{saved:?}");
}

/// A view's write to another machine reads that machine's lists again, and keeps them, off the
/// router's runtime.
#[test]
fn a_write_there_needs_no_runtime_from_the_caller() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_h, there) = fake(Overrides::default());
    let (_l, local) = fake(Overrides::default());
    let client = Client::new();
    let (_host, _router, services, project) = rt.block_on(async {
        let host = Host::start(there.clone()).await;
        let (router, services) = client.start(local);
        let key = add(&services, &host).await;
        lists_read(&services, &[&host.services]).await;
        let all = services.projects.list_projects().await.unwrap();
        let theirs = all.into_iter().find(|p| machine_of(&p.id) == Some(&*key));
        (host, router, services, theirs.expect("its project").id)
    });
    // What it reads again has changed, and is kept.
    rt.block_on(there.projects.set_project_group(bare_id(&project), "g"))
        .unwrap();
    let gone = futures::executor::block_on(services.projects.delete_project(&project));
    assert!(gone.is_ok(), "{gone:?}");
}
