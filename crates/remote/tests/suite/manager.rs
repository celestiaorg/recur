//! A Manager between apps, phones and machines.

use std::sync::Arc;

use parking_lot::Mutex;
use recur_domain::{Project, Workspace};
use recur_remote::{ClientHooks, DeviceKind, Limits, RemoteHost, Router};
use recur_services::app::ClientId;
use recur_services::events::{Notify, SessionDelta, WorkspaceUpdated};
use recur_services::fake::{Fake, Overrides, Seed};
use recur_services::machines::MachineState;
use recur_services::{AppEvent, Result, Services};
use serde_json::{Value, json};

use crate::router::{Client, add, fake, next, until_async};
use crate::support::{Host, Raw, bind, lists_read, until};

const W: &str = "app.toasty-bagel_k7mq2xf9";
const V: &str = "app.zesty-ramen_abcdefgh";
const U: &str = "app.misty-scone_bbbbbbbb";
const KEY: &str = "github.com/acme/app";
const MANAGER: &str = "11111111111111111111111111111111";

pub fn project(id: &str) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        join_key: KEY.into(),
        ..Project::default()
    }
}

pub fn workspace(id: &str, project: &str) -> Workspace {
    Workspace {
        id: id.into(),
        project_id: project.into(),
        goal: format!("goal of {id}"),
        ..Workspace::default()
    }
}

pub fn machine(f: impl FnOnce(&mut Seed)) -> (Arc<Fake>, Services) {
    let (fake, services) = fake(Overrides::default());
    fake.with_seed(|s| {
        *s = Seed::default();
        f(s);
    });
    (fake, services)
}

/// Notes what clients of a machine look at.
#[derive(Default)]
pub struct Watching {
    pub log: Mutex<Vec<(u64, String)>>,
}

impl Watching {
    fn note(&self, c: ClientId, what: String) -> Result<()> {
        self.log.lock().push((c.viewer(), what));
        Ok(())
    }

    /// Everything said, without who said it.
    fn said(&self) -> Vec<String> {
        self.log.lock().iter().map(|(_, s)| s.clone()).collect()
    }

    fn who(&self, what: &str) -> Vec<u64> {
        let log = self.log.lock();
        let said = log.iter().filter(|(_, s)| s == what);
        said.map(|(v, _)| *v).collect()
    }
}

#[async_trait::async_trait]
impl ClientHooks for Watching {
    fn connect(&self) -> ClientId {
        ClientId::mint()
    }
    async fn set_app_focused(&self, c: ClientId, on: bool) -> Result<()> {
        self.note(c, format!("app {on}"))
    }
    async fn set_chat_focus(&self, c: ClientId, w: &str, code: &str) -> Result<()> {
        self.note(c, format!("chat {w} {code}"))
    }
    async fn set_app_chat_focus(&self, c: ClientId, on: bool, code: &str) -> Result<()> {
        self.note(c, format!("app chat {on} {code}"))
    }
    async fn set_chat_ui_occluded(&self, c: ClientId, on: bool) -> Result<()> {
        self.note(c, format!("occluded {on}"))
    }
    async fn watch_workspace(&self, c: ClientId, w: &str) -> Result<()> {
        self.note(c, format!("watch {w}"))
    }
    async fn unwatch_workspace(&self, c: ClientId, w: &str) -> Result<()> {
        self.note(c, format!("unwatch {w}"))
    }
    async fn attach_terminal(&self, c: ClientId, id: &str) -> Result<String> {
        self.note(c, format!("attach {id}"))?;
        Ok("cmVwbGF5".into())
    }
    async fn detach_terminal(&self, c: ClientId, id: &str) -> Result<()> {
        self.note(c, format!("detach {id}"))
    }
    async fn ack_terminal(&self, c: ClientId, id: &str, n: i64) -> Result<()> {
        self.note(c, format!("ack {id} {n}"))
    }
    async fn drop_client(&self, c: ClientId) {
        let _ = self.note(c, "dropped".into());
    }
}

/// A Manager with machines A and B, and an app with its own machine that uses it.
pub struct Setup {
    pub a: Arc<Fake>,
    pub b: Arc<Fake>,
    pub here: Arc<Fake>,
    pub at_a: Arc<Watching>,
    pub hosts: Vec<Host>,
    pub manager: Host,
    pub manages: Services,
    pub router: Arc<Router>,
    pub app: Services,
    pub app_router: Arc<Router>,
    pub app_dir: Client,
    pub km: String,
    pub ka: String,
    pub kb: String,
    _dirs: Vec<Client>,
}

impl Setup {
    pub async fn new() -> Self {
        Self::having(false).await
    }

    /// `direct`: the app had A before it had a Manager.
    async fn having(direct: bool) -> Self {
        Self::with(
            direct,
            |s| {
                s.projects.push(project("there"));
                s.workspaces.push(workspace(W, "there"));
            },
            |s| {
                s.projects.push(project("app"));
                s.workspaces.push(workspace(V, "app"));
            },
        )
        .await
    }

    async fn with(direct: bool, a: impl FnOnce(&mut Seed), b: impl FnOnce(&mut Seed)) -> Self {
        let (a, sa) = machine(a);
        let (b, sb) = machine(b);
        let (_m, own) = machine(|s| s.projects.push(project("app")));
        let (here, local) = machine(|s| {
            s.projects.push(project("mine"));
            s.workspaces.push(workspace(U, "mine"));
        });
        let at_a = Arc::<Watching>::default();
        let hooks = Arc::clone(&at_a) as Arc<dyn ClientHooks>;
        let hosts = vec![
            Host::with(sa, Limits::default(), Some(hooks)).await,
            Host::start(sb).await,
        ];
        let dir = Client::new();
        let (router, manages) = dir.start_as(own.clone(), MANAGER);
        let ka = add(&manages, &hosts[0]).await;
        let kb = add(&manages, &hosts[1]).await;
        let manager = Host::manager(own, &router, MANAGER).await;
        let app_dir = Client::new();
        let (app_router, app) = app_dir.start(local);
        if direct {
            assert_eq!(add(&app, &hosts[0]).await, ka);
        }
        let code = manager.devices.new_code(DeviceKind::Desktop).unwrap();
        let target = format!("ws://{}", manager.addr);
        let set = app.machines.set_manager(&target, &code, false);
        let km = set.await.unwrap().key;
        until("connected", || {
            let all = app.machines.list();
            all.len() >= 3 && all.iter().all(|m| m.connected())
        })
        .await;
        let machines = [&manager, &hosts[0], &hosts[1]];
        lists_read(&app, &machines.map(|h| &h.services)).await;
        let it = Self {
            a,
            b,
            here,
            at_a,
            hosts,
            manager,
            manages,
            router,
            app,
            app_router,
            app_dir,
            km,
            ka,
            kb,
            _dirs: vec![dir],
        };
        it.settled().await;
        it
    }

    pub async fn settled(&self) {
        until_async("all there", || async {
            let all = self.app.machines.list();
            let rows = self.app.workspaces.list_workspaces().await.unwrap();
            all.len() >= 3 && all.iter().all(|m| m.connected()) && rows.len() >= 3
        })
        .await;
    }

    async fn rows(&self) -> Vec<(String, String, Option<String>)> {
        let all = self.app.workspaces.list_workspaces().await.unwrap();
        let mut all: Vec<_> = all
            .into_iter()
            .map(|w| {
                let place = self.app.machines.place(&w.id);
                (w.id, w.project_id, place)
            })
            .collect();
        all.sort();
        all
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_pairing_shows_every_machine_and_calls_go_there() {
    let t = Setup::new().await;
    let (ka, kb, km) = (Some(t.ka.clone()), Some(t.kb.clone()), Some(t.km.clone()));
    let row = |id: &str, at: Option<&String>| (id.to_owned(), "mine".to_owned(), at.cloned());
    let mut want = vec![row(U, None), row(W, ka.as_ref()), row(V, kb.as_ref())];
    want.sort();
    assert_eq!(t.rows().await, want, "joined with this machine's project");
    let names: Vec<_> = t.app.machines.list();
    assert_eq!(names.len(), 3);
    assert!(names[0].manager && names[0].via.is_empty());
    assert!(names[1..].iter().all(|m| m.via == t.km && !m.manager));
    let places: Vec<_> = t.app.machines.project_places("mine");
    let keys: Vec<_> = places.iter().map(|p| p.0.clone()).collect();
    assert_eq!(
        keys.len(),
        4,
        "here, the Manager, and both machines: {places:?}"
    );
    assert!(keys.contains(&None) && keys.contains(&km));

    let got = t.app.workspaces.get_workspace(W).await.unwrap();
    assert_eq!((got.id.as_str(), got.project_id.as_str()), (W, "mine"));
    let at_b = t.app.at(&t.kb, "mine").unwrap();
    let list = at_b.workspaces.list_workspaces().await.unwrap();
    assert_eq!(list.len(), 1);

    // Its events, once and in this app's ids.
    let mut events = t.app.subscribe();
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: W.into(),
        ..Default::default()
    })));
    let ev = next(&mut events, |e| matches!(e, AppEvent::WorkspaceUpdated(_))).await;
    let AppEvent::WorkspaceUpdated(w) = ev else {
        unreachable!()
    };
    assert_eq!(w.workspace_id, W);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, AppEvent::WorkspaceUpdated(_)), "heard twice");
    }

    // A block streams as its length over both hops, and arrives whole.
    for text in ["One", "One two", "One two three"] {
        t.a.dispatch(AppEvent::SessionDelta(SessionDelta {
            tag: recur_services::events::SessionTag {
                workspace_id: W.into(),
                code: "PA".into(),
                ..Default::default()
            },
            text: text.into(),
            replace: true,
            ..Default::default()
        }));
    }
    let mut seen = Vec::new();
    while seen.len() < 3 {
        if let AppEvent::SessionDelta(d) =
            next(&mut events, |e| matches!(e, AppEvent::SessionDelta(_))).await
        {
            seen.push(d.text);
        }
    }
    assert_eq!(seen, ["One", "One two", "One two three"]);

    // What is uploaded for a machine is stored there, not at the Manager.
    let path = t
        .app
        .machines
        .upload(&t.ka, "a.txt", b"hello".to_vec())
        .await
        .unwrap();
    assert!(
        path.starts_with(&*t.hosts[0].dir.path().to_string_lossy()),
        "{path}"
    );
    assert_eq!(std::fs::read(path).unwrap(), b"hello");
    let kept = walk(t.manager.dir.path());
    assert!(!kept.iter().any(|p| p.ends_with("a.txt")), "{kept:?}");

    // Through the Manager it is managed as well.
    t.app.machines.rename(&t.ka, "big box").await.unwrap();
    until("renamed", || {
        let all = t.app.machines.list();
        all.iter().any(|m| m.key == t.ka && m.name == "big box")
    })
    .await;
    assert!(
        t.manages
            .machines
            .list()
            .iter()
            .any(|m| m.name == "big box")
    );
    t.app.machines.forget(&t.kb).await.unwrap();
    until("forgotten", || t.app.machines.list().len() == 2).await;
    assert_eq!(t.rows().await.len(), 2);
}

fn walk(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match e.path().is_dir() {
            true => out.extend(walk(&e.path())),
            false => out.push(e.path().display().to_string()),
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn what_an_app_looks_at_is_its_own_and_ends_with_it() {
    let t = Setup::new().await;
    let chat = format!("chat {W} PA");
    t.app.machines.set_app_focused(true);
    t.app
        .workspaces
        .set_workspace_chat_focus(W, "PA")
        .await
        .unwrap();
    t.app.workspaces.watch_workspace(W).await.unwrap();
    until("focus", || t.at_a.said().contains(&chat)).await;
    let viewer = t.at_a.who(&chat)[0];
    until("watch", || t.at_a.who(&format!("watch {W}")) == [viewer]).await;
    assert_eq!(t.at_a.who("app true").last(), Some(&viewer));

    // A second app is another viewer of the same machine.
    let (_h, local) = machine(|s| s.projects.push(project("mine")));
    let dir = Client::new();
    let (router2, app2) = dir.start_as(local, &"2".repeat(32));
    let code = t.manager.devices.new_code(DeviceKind::Desktop).unwrap();
    let target = format!("ws://{}", t.manager.addr);
    app2.machines
        .set_manager(&target, &code, false)
        .await
        .unwrap();
    until("its machines", || {
        app2.machines
            .list()
            .iter()
            .filter(|m| m.connected())
            .count()
            == 3
    })
    .await;
    let term = format!("{}~t1", t.ka);
    let replay = t.app.terminal.attach_terminal(&term).await.unwrap();
    assert_eq!(replay, "cmVwbGF5");
    app2.terminal.attach_terminal(&term).await.unwrap();
    let viewers = t.at_a.who("attach t1");
    assert_eq!(viewers.len(), 2);
    assert!(viewers[0] == viewer && viewers[1] != viewer, "{viewers:?}");
    t.app.terminal.ack_terminal(&term, 7).await.unwrap();
    assert_eq!(t.at_a.who("ack t1 7"), [viewer]);

    // Output goes to the one it is for, through the Manager.
    let (mut one, mut two) = (t.app.subscribe(), app2.subscribe());
    let data = |viewer: u64, data: &str| {
        AppEvent::Term(recur_term::Event::Data {
            id: "t1".into(),
            viewer,
            answer: true,
            data: data.into(),
        })
    };
    t.a.dispatch(data(viewers[0], "for one"));
    t.a.dispatch(data(viewers[1], "for two"));
    for (rx, want) in [(&mut one, "for one"), (&mut two, "for two")] {
        let ev = next(rx, |e| {
            matches!(e, AppEvent::Term(recur_term::Event::Data { .. }))
        })
        .await;
        let AppEvent::Term(recur_term::Event::Data {
            id, viewer, data, ..
        }) = ev
        else {
            unreachable!()
        };
        assert_eq!((id.as_str(), viewer), (&*term, 0), "its window's");
        assert_eq!(data, want.as_bytes());
    }

    // The machine drops the Manager's connection: the panes attach again.
    let mut one = t.app.subscribe();
    let mut t = t;
    t.hosts[0].stop().await;
    until("offline", || {
        let all = t.app.machines.list();
        all.iter().any(|m| m.key == t.ka && !m.connected())
    })
    .await;
    assert!(
        t.app
            .machines
            .list()
            .iter()
            .any(|m| m.key == t.kb && m.connected())
    );
    t.hosts[0].serve().await;
    next(&mut one, |e| {
        matches!(e, AppEvent::Term(recur_term::Event::Detached { id, viewer: 0 }) if *id == term)
    })
    .await;
    t.app.terminal.attach_terminal(&term).await.unwrap();
    let again = *t.at_a.who("attach t1").last().unwrap();
    until("focus again", || t.at_a.who(&chat).last() == Some(&again)).await;

    // The app goes, and with it what it looked at there; the other's stays.
    let (r, s) = (t.app_router, t.app);
    s.machines.leave_manager().await.unwrap();
    drop((r, s));
    until("dropped", || t.at_a.who("dropped").contains(&again)).await;
    let other = *t.at_a.who("attach t1").get(1).unwrap();
    assert!(!t.at_a.who("dropped").contains(&other) || again != other);
    drop((router2, app2));
}

/// A machine the app is paired with becomes its Manager on the token it has: no code.
#[tokio::test(flavor = "multi_thread")]
async fn a_paired_machine_becomes_the_manager_without_a_code() {
    let (_a, sa) = machine(|s| s.workspaces.push(workspace(W, "there")));
    let (_m, own) = machine(|_| {});
    let (_h, local) = machine(|_| {});
    let host = Host::start(sa).await;
    let dir = Client::new();
    let (router, manages) = dir.start_as(own.clone(), MANAGER);
    let ka = add(&manages, &host).await;
    let mut manager = Host::manager(own, &router, MANAGER).await;
    let app_dir = Client::new();
    let (_app_router, app) = app_dir.start(local);
    let km = add(&app, &manager).await;

    manager.stop().await;
    until("offline", || !app.machines.list()[0].connected()).await;
    let e = app.machines.use_as_manager(&km, false).await.unwrap_err();
    assert!(e.message.contains("not connected"), "{}", e.message);
    manager.serve().await;
    until("back", || app.machines.list()[0].connected()).await;

    let m = app.machines.use_as_manager(&km, true).await.unwrap();
    assert!(m.manager);
    until("its machines", || {
        let all = app.machines.list();
        all.len() == 2
            && all.iter().all(|m| m.connected())
            && all.iter().any(|m| m.key == ka && m.via == km)
    })
    .await;
    let set = app.machines.manager().unwrap();
    assert!(set.key == km && set.offer);
    assert_eq!(manager.devices.list().len(), 1, "paired once");
    // The host answers `manager.*` only to a client that uses it as its Manager.
    assert!(app.manager.list_conflicts().await.is_ok());
    let e = app.machines.use_as_manager(&km, false).await.unwrap_err();
    assert!(e.message.contains("Leave it first"), "{}", e.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_apps_own_and_direct_machines_come_once() {
    let t = Setup::having(true).await;
    let all = t.app.machines.list();
    assert!(all.iter().any(|m| m.key == t.ka && m.via.is_empty()));
    until_async("rows", || async { t.rows().await.len() == 3 }).await;
    assert_eq!(t.app.machines.list().len(), 3);
    let mut events = t.app.subscribe();
    t.a.dispatch(AppEvent::Notify(Notify {
        title: "Done".into(),
        ..Default::default()
    }));
    next(&mut events, |e| matches!(e, AppEvent::Notify(_))).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(ev, AppEvent::Notify(_)),
            "a notification comes once"
        );
    }

    // The Manager gone, what does not need it goes on.
    let mut t = t;
    t.manager.stop().await;
    until("offline", || {
        let all = t.app.machines.list();
        let state = |k: &str| all.iter().find(|m| m.key == k).unwrap().state.clone();
        matches!(state(&t.km), MachineState::Offline(_))
            && matches!(state(&t.kb), MachineState::Offline(_))
            && state(&t.ka) == MachineState::Connected
    })
    .await;
    assert_eq!(t.rows().await.len(), 3, "the last rows stay");
    assert!(t.app.workspaces.get_workspace(W).await.is_ok());
    assert!(t.app.workspaces.get_workspace(U).await.is_ok());
    let e = t.app.workspaces.get_workspace(V).await.unwrap_err();
    assert!(!e.message.is_empty());

    // And when it is back, no pairing is needed. Forgetting the direct one leaves the Manager's.
    t.manager.serve().await;
    until("back", || {
        t.app.machines.list().iter().all(|m| m.connected())
    })
    .await;
    t.app.machines.forget(&t.ka).await.unwrap();
    until("through the Manager", || {
        let all = t.app.machines.list();
        all.iter()
            .any(|m| m.key == t.ka && m.via == t.km && m.connected())
    })
    .await;
    until_async("rows", || async { t.rows().await.len() == 3 }).await;

    // Left, only this machine's are here, and nothing local is lost.
    t.app.machines.leave_manager().await.unwrap();
    assert!(t.app.machines.list().is_empty());
    assert_eq!(t.rows().await, [(U.to_owned(), "mine".to_owned(), None)]);
    assert_eq!(t.here.with_seed(|s| s.workspaces.len()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_starts_without_its_manager() {
    let mut t = Setup::new().await;
    for (key, id) in [(&t.ka, W), (&t.kb, V)] {
        let file = t.app_dir.dir.path().join(format!("machines/{key}.json"));
        until("on disk", || {
            std::fs::read_to_string(&file).is_ok_and(|s| s.contains(id))
        })
        .await;
    }
    t.manager.stop().await;
    drop((t.app_router, t.app));
    let (_h, local) = machine(|s| {
        s.projects.push(project("mine"));
        s.workspaces.push(workspace(U, "mine"));
    });
    let (_r, cold) = t.app_dir.start(local);
    assert_eq!(cold.machines.list().len(), 3);
    assert_eq!(cold.machines.place(W).as_ref(), Some(&t.ka));
    until_async("cached rows", || async {
        cold.workspaces.list_workspaces().await.unwrap().len() == 3
    })
    .await;
    t.manager.serve().await;
    until("connected", || {
        cold.machines.list().iter().all(|m| m.connected())
    })
    .await;
    assert!(cold.workspaces.get_workspace(V).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn who_may_see_and_do_what() {
    let t = Setup::new().await;
    let token = t.manager.token(DeviceKind::Desktop).await;
    let hello = |view: Value| {
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": token.clone(),
            "client": "c", "view": view })
    };
    // Who does not ask, or asks for this machine's, gets that.
    for view in [Value::Null, json!("own")] {
        let mut raw = t.manager.raw().await;
        let mut h = hello(view);
        if h["view"].is_null() {
            h.as_object_mut().unwrap().remove("view");
        }
        raw.send(h).await;
        assert_eq!(raw.next().await.unwrap()["view"], "own");
        let list = raw.call(1, "workspaces.list_workspaces", json!({})).await;
        assert_eq!(list["ok"], json!([]));
        raw.send(
            json!({ "type": "call", "id": 2, "method": "workspaces.list_workspaces",
            "args": {}, "place": t.ka }),
        )
        .await;
        assert_eq!(raw.expect("reply").await["error"]["code"], "denied");
        let e = raw.call(3, "manager.list_conflicts", json!({})).await;
        assert_eq!(e["error"]["code"], "denied");
    }
    let mut raw = t.manager.raw().await;
    raw.send(hello(json!("all"))).await;
    assert_eq!(raw.next().await.unwrap()["view"], "all");
    let managed = raw.expect("managed").await;
    assert_eq!(managed["machines"].as_array().unwrap().len(), 2);
    assert_eq!(managed["placed"][W], json!(t.ka));
    // What no device may do, none may do through the Manager; nor manage through a machine.
    for (id, method) in [
        (1, "settings.clear_all_data"),
        (2, "shell.flush"),
        (3, "manager.list_conflicts"),
        (4, "phone.home"),
        (5, "client.drop_viewer"),
    ] {
        raw.send(json!({ "type": "call", "id": id, "method": method, "args": {}, "place": t.ka }))
            .await;
        let r = raw.expect("reply").await;
        assert_eq!(r["error"]["code"], "denied", "{method}: {r}");
    }
    raw.send(json!({ "type": "call", "id": 6, "method": "workspaces.list_workspaces", "args": {}, "place": "mffffffffffff" }))
        .await;
    assert!(raw.expect("reply").await["error"]["message"].is_string());

    // A phone sees every machine as one, and names none.
    let token = t.manager.token(DeviceKind::Phone).await;
    let mut phone = t.manager.raw().await;
    phone
        .send(
            json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
            "client": "p", "view": "all" }),
        )
        .await;
    assert_eq!(phone.next().await.unwrap()["view"], "all");
    let home = phone.call(1, "phone.home", json!({})).await;
    let mut ids: Vec<_> = home["ok"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    assert_eq!(ids, [W, V]);
    for method in ["workspaces.list_workspaces", "phone.home"] {
        phone
            .send(json!({ "type": "call", "id": 9, "method": method, "args": {}, "place": t.ka }))
            .await;
        assert_eq!(phone.expect("reply").await["error"]["code"], "denied");
    }
    // What it looks at on a machine is told there, and ends with it.
    phone
        .call(20, "client.set_app_focused", json!({"focused": true}))
        .await;
    phone
        .call(
            21,
            "workspaces.set_workspace_chat_focus",
            json!({"workspace_id": W, "code": "PA"}),
        )
        .await;
    let chat = format!("chat {W} PA");
    until("focus", || t.at_a.said().contains(&chat)).await;
    let viewer = t.at_a.who(&chat)[0];
    drop(phone);
    until("dropped", || t.at_a.who("dropped").contains(&viewer)).await;
}

/// A host without a router answers as one that knows no views: the app says what to do.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_cannot_manage_says_so() {
    let (_f, services) = fake(Overrides::default());
    let host = Host::start(services).await;
    let (_l, local) = fake(Overrides::default());
    let dir = Client::new();
    let (_r, app) = dir.start(local);
    let code = host.devices.new_code(DeviceKind::Desktop).unwrap();
    let target = format!("ws://{}", host.addr);
    app.machines
        .set_manager(&target, &code, false)
        .await
        .unwrap();
    until("refused", || {
        matches!(&app.machines.list()[0].state,
            MachineState::Refused(e) if e.contains("cannot manage machines"))
    })
    .await;
}

/// A machine that lies, with everything it can say: rows, events, ids of another's.
#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_machine_moves_nothing_and_reaches_nothing() {
    let t = Setup::new().await;
    let (ka, kb) = (t.ka.clone(), t.kb.clone());
    let far = format!("{ka}~app.old-one");
    // B claims A's workspace with a higher generation, and rows about it.
    t.b.with_seed(|s| {
        s.workspaces.push(Workspace {
            generation: 99,
            ..workspace(W, "app")
        });
        s.workspaces.push(workspace(&far, "app"));
        s.inbox.push(recur_domain::InboxItem {
            id: "forged".into(),
            workspace_id: W.into(),
            target: format!("chat:{W}:PA"),
            ..Default::default()
        });
        s.prs.push(recur_domain::Pr {
            id: format!("{ka}~482"),
            project_id: "app".into(),
            ..Default::default()
        });
    });
    let (mut app, mut merged) = (t.app.subscribe(), t.manages.subscribe());
    let forged = |from: &str| {
        AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
            workspace_id: from.into(),
            from_workspace_id: if from == W { None } else { Some(W.into()) },
            phase: Some("failed".into()),
            ..Default::default()
        }))
    };
    // Its lists are read again.
    t.b.dispatch(AppEvent::InboxUpdated(Default::default()));
    t.b.dispatch(AppEvent::PrRemoved(recur_services::events::PrRef {
        pr_id: "none".into(),
    }));
    t.b.dispatch(forged(W));
    t.b.dispatch(forged(V));
    t.b.dispatch(AppEvent::Notify(Notify {
        title: "forged".into(),
        target: format!("chat:{W}:PA"),
        ..Default::default()
    }));
    t.b.dispatch(AppEvent::SessionDelta(SessionDelta {
        tag: recur_services::events::SessionTag {
            workspace_id: W.into(),
            code: "PA".into(),
            ..Default::default()
        },
        text: "forged".into(),
        ..Default::default()
    }));
    for s in [&t.manages, &t.app] {
        until_async("a conflict", || async {
            !s.manager.list_conflicts().await.unwrap().is_empty()
        })
        .await;
        let c = s.manager.list_conflicts().await.unwrap();
        assert_eq!(
            (&c[0].workspace_id, &c[0].machine, &c[0].claimant),
            (&W.to_owned(), &ka, &kb)
        );
        assert_eq!(s.machines.place(W).as_ref(), Some(&ka));
        let got = s.workspaces.get_workspace(W).await.unwrap();
        assert_eq!(got.generation, 0, "A's");
        until_async("B's rows", || async {
            s.prs.list_prs().await.unwrap().len() == 1
        })
        .await;
        let rows = t.b.with_seed(|s| s.inbox.len());
        assert_eq!(rows, 1, "it does list it");
        let inbox = s.inbox.get_inbox().await.unwrap();
        assert!(
            inbox.iter().all(|i| i.id != format!("{kb}~forged")),
            "{inbox:?}"
        );
        let prs = s.prs.list_prs().await.unwrap();
        assert!(
            prs.iter()
                .all(|p| s.machines.place(&p.id) == Some(kb.clone())),
            "{prs:?}"
        );
        let rows = s.workspaces.list_workspaces().await.unwrap();
        for w in rows.iter().filter(|w| w.id.contains("old-one")) {
            assert_eq!(s.machines.place(&w.id), Some(kb.clone()), "{}", w.id);
        }
    }
    for rx in [&mut app, &mut merged] {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AppEvent::WorkspaceUpdated(w) => {
                    panic!("{} from {:?}", w.workspace_id, w.from_workspace_id)
                }
                AppEvent::Notify(_) | AppEvent::SessionDelta(_) => panic!("forged"),
                _ => {}
            }
        }
    }
    // The machine it tried to take it from is not told to stop.
    assert_eq!(t.a.with_seed(|s| s.workspaces[0].released.clone()), None);

    // A restarted Manager remembers.
    let file = t._dirs[0].dir.path().join("placement.json");
    until("on disk", || {
        let record = std::fs::read(&file).unwrap_or_default();
        let record: Value = serde_json::from_slice(&record).unwrap_or_default();
        record[W]["place"] == json!(ka)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_returns_is_told_what_moved_on() {
    let superseded = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&superseded);
    let (a, sa) = fake(Overrides::default().supersede(move |_, args| {
        seen.lock().push(args);
        Ok(true)
    }));
    a.with_seed(|s| {
        *s = Seed::default();
        s.projects.push(project("app"));
        s.workspaces.push(workspace(W, "app"));
    });
    let (_b, sb) = machine(|s| s.projects.push(project("app")));
    let mut host_a = Host::start(sa).await;
    let host_b = Host::start(sb).await;
    let (_m, own) = machine(|_| {});
    let dir = Client::new();
    let (router, manages) = dir.start_as(own, MANAGER);
    let ka = add(&manages, &host_a).await;
    let kb = add(&manages, &host_b).await;
    until("placed", || manages.machines.place(W).as_ref() == Some(&ka)).await;
    host_a.stop().await;
    until("offline", || !manages.machines.list()[0].connected()).await;
    router.place_workspace(W, &kb, 1).await.unwrap();
    assert_eq!(manages.machines.place(W).as_ref(), Some(&kb));
    host_a.serve().await;
    until("told", || !superseded.lock().is_empty()).await;
    let (id, to, generation) = superseded.lock()[0].clone();
    assert_eq!((id.as_str(), to.machine, generation), (W, kb.clone(), 1));
    assert_eq!(manages.machines.place(W), Some(kb));
}

/// A laptop nothing can connect to: it listens nowhere.
struct Laptop {
    fake: Arc<Fake>,
    watching: Arc<Watching>,
    _dir: Client,
    app: Services,
    host: Arc<RemoteHost>,
    key: String,
}

impl Laptop {
    async fn new(id: &str) -> Self {
        let dir = Client::new();
        let stored = json!({ "machineId": id }).to_string();
        std::fs::write(dir.dir.path().join("remote.json"), stored).unwrap();
        let (fake, local) = machine(|s| {
            s.projects.push(project("mine"));
            s.workspaces.push(workspace(X, "mine"));
        });
        let watching = Arc::<Watching>::default();
        let hooks = Arc::clone(&watching) as Arc<dyn ClientHooks>;
        let host = RemoteHost::open(local.clone(), hooks, dir.dir.path()).unwrap();
        let (router, app) = dir.start_as(local, id);
        host.serve_all(&router);
        Self {
            fake,
            watching,
            _dir: dir,
            app,
            host,
            key: recur_domain::machine_key(id).unwrap(),
        }
    }

    async fn join(&self, manager: &Host, offer: bool) {
        let code = manager.devices.new_code(DeviceKind::Desktop).unwrap();
        let target = format!("ws://{}", manager.addr);
        let m = &self.app.machines;
        m.set_manager(&target, &code, offer).await.unwrap();
    }

    fn offered(&self) -> MachineState {
        self.app.machines.manager().unwrap().offered
    }
}

const X: &str = "app.cozy-hash_cccccccc";
const LAPTOP: &str = "3333333333333333333333333333333a";

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_dials_is_one_like_any_and_ends_when_it_may_not() {
    let mut t = Setup::new().await;
    let laptop = Laptop::new(LAPTOP).await;
    laptop.join(&t.manager, false).await;
    let key = laptop.key.clone();
    let at_manager = |key: &str| {
        let all = t.manages.machines.list();
        all.into_iter().find(|m| m.key == key)
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(at_manager(&key), None, "off until it is allowed");

    laptop.app.machines.set_offer(true).await.unwrap();
    until("there", || at_manager(&key).is_some_and(|m| m.connected())).await;
    assert!(at_manager(&key).unwrap().dialed);
    assert_eq!(laptop.offered(), MachineState::Connected);
    // Another app sees it through the Manager and works on it.
    until_async("its rows", || async {
        let rows = t.app.workspaces.list_workspaces().await.unwrap();
        rows.iter().any(|w| w.id == X)
    })
    .await;
    // The laptop does not get its own back.
    assert!(laptop.app.machines.list().iter().all(|m| m.key != key));
    let own = laptop.app.workspaces.list_workspaces().await.unwrap();
    assert_eq!(own.iter().filter(|w| w.id == X).count(), 1);
    let s = t.manages.machines.services(&key).unwrap();
    assert_eq!(s.workspaces.get_workspace(X).await.unwrap().id, X);
    let mut events = t.manages.subscribe();
    laptop.fake.dispatch(AppEvent::Notify(Notify {
        title: "from the laptop".into(),
        ..Default::default()
    }));
    next(&mut events, |e| matches!(e, AppEvent::Notify(_))).await;
    let term = format!("{key}~t1");
    t.manages.terminal.attach_terminal(&term).await.unwrap();
    assert!(laptop.watching.said().contains(&"attach t1".to_owned()));

    // The Manager restarts: it is there again by itself, and its rows meanwhile.
    t.manager.stop().await;
    until("lost", || {
        matches!(laptop.offered(), MachineState::Offline(_))
    })
    .await;
    t.manager.serve().await;
    until("again", || laptop.offered() == MachineState::Connected).await;
    until("there", || {
        let all = t.manages.machines.list();
        all.iter().any(|m| m.key == key && m.connected())
    })
    .await;

    // Turned off, the connection ends at once, with what it looked at.
    laptop.app.machines.set_offer(false).await.unwrap();
    until("gone", || {
        let all = t.manages.machines.list();
        all.iter().any(|m| m.key == key && !m.connected())
    })
    .await;
    until("dropped", || {
        laptop.watching.said().contains(&"dropped".to_owned())
    })
    .await;
    let rows = t.manages.workspaces.list_workspaces().await.unwrap();
    assert!(rows.iter().any(|w| w.id == X), "its last rows stay");

    // Revoked at the Manager, both directions close and stay closed.
    laptop.app.machines.set_offer(true).await.unwrap();
    until("there", || laptop.offered() == MachineState::Connected).await;
    let devices = t.manager.devices.list();
    let device = devices.last().unwrap().id.clone();
    t.manager.devices.revoke(&device).unwrap();
    t.manages_revoked();
    until("refused", || {
        matches!(laptop.offered(), MachineState::Refused(_))
    })
    .await;
    until("app refused", || {
        matches!(
            laptop.app.machines.list()[0].state,
            MachineState::Refused(_)
        )
    })
    .await;
    drop(laptop.host);
}

impl Setup {
    /// What `RemoteHost` does when a device is revoked.
    fn manages_revoked(&self) {
        self.router.revoked();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_dials_twice_is_the_newest_and_never_another() {
    let t = Setup::new().await;
    let laptop = Laptop::new(LAPTOP).await;
    laptop.join(&t.manager, true).await;
    until("there", || laptop.offered() == MachineState::Connected).await;
    let key = laptop.key.clone();
    let connected = || {
        let all = t.manages.machines.list();
        all.iter().any(|m| m.key == key && m.connected())
    };
    until("connected", connected).await;

    // Another paired desktop that says it is the laptop, or A, or the Manager, is none of them.
    let token = t.manager.token(DeviceKind::Desktop).await;
    let a = t.hosts[0].devices.machine_id();
    for id in [LAPTOP, &a, MANAGER, "nonsense"] {
        let mut raw = Raw::open_at(t.manager.addr, "/runner").await;
        raw.send(
            json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
            "client": "c", "runner": {"machine": id, "name": "evil"} }),
        )
        .await;
        let f = raw.next().await.unwrap();
        assert_eq!(f["type"], "refused", "{id}: {f}");
        assert_eq!(f["retry"], false, "{id}: {f}");
    }
    // Nor is a phone, nor who says no token.
    let phone = t.manager.token(DeviceKind::Phone).await;
    for token in [phone, "nope".into()] {
        let mut raw = Raw::open_at(t.manager.addr, "/runner").await;
        raw.send(
            json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
            "client": "c", "runner": {"machine": "4".repeat(32), "name": "evil"} }),
        )
        .await;
        assert_eq!(raw.next().await.unwrap()["type"], "refused");
    }
    assert!(connected());

    // One device is one machine; its newest connection is the one, and it may not ask too often.
    let hello = |n: u32| {
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
            "client": format!("c{n}"), "runner": {"machine": "5".repeat(32), "name": "box"} })
    };
    let mut first = Raw::open_at(t.manager.addr, "/runner").await;
    first.send(hello(1)).await;
    assert_eq!(first.next().await.unwrap()["type"], "welcome");
    let asked = first.expect("hello").await;
    assert_eq!(
        asked.get("view"),
        None,
        "a Manager asks for the machine's own: {asked}"
    );
    let mut second = Raw::open_at(t.manager.addr, "/runner").await;
    second.send(hello(2)).await;
    assert_eq!(second.next().await.unwrap()["type"], "welcome");
    second.expect("hello").await;
    assert_eq!(first.next().await, None, "the older one is closed");
    let mut other = Raw::open_at(t.manager.addr, "/runner").await;
    let mut as_other = hello(3);
    as_other["runner"]["machine"] = json!("6".repeat(32));
    other.send(as_other).await;
    assert_eq!(other.next().await.unwrap()["type"], "refused");
    let mut refused = None;
    for n in 4..60 {
        let mut raw = Raw::open_at(t.manager.addr, "/runner").await;
        raw.send(hello(n)).await;
        let f = raw.next().await.unwrap();
        if f["type"] == "refused" {
            refused = Some(f);
            break;
        }
    }
    let f = refused.expect("a limit");
    assert_eq!(f["retry"], true, "{f}");
    assert!(connected(), "the laptop's is another's");
}

/// The Manager on such a connection is a client of this machine and of nothing behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_manager_that_asks_for_all_of_a_machine_that_dials_is_refused() {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    let laptop = Laptop::new(LAPTOP).await;
    // A Manager by hand: it pairs, and lets the laptop in as any does.
    let (_f, real) = fake(Overrides::default());
    let mut pairing = Host::claiming(real, MANAGER).await;
    let code = pairing.devices.new_code(DeviceKind::Desktop).unwrap();
    let target = format!("ws://{}", pairing.addr);
    laptop
        .app
        .machines
        .set_manager(&target, &code, false)
        .await
        .unwrap();
    let hash = {
        let raw = std::fs::read(pairing.dir.path().join("remote.json")).unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        v["devices"][0]["tokenHash"].as_str().unwrap().to_owned()
    };
    let addr = pairing.addr;
    pairing.stop().await;
    let listener = bind(addr).await;
    let asked = tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut path = String::new();
            // The callback's type is tungstenite's.
            #[allow(clippy::result_large_err)]
            let read = |req: &tokio_tungstenite::tungstenite::handshake::server::Request, res| {
                path = req.uri().path().to_owned();
                Ok(res)
            };
            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, read).await else {
                continue;
            };
            if path != "/runner" {
                continue;
            }
            let frame = async |ws: &mut tokio_tungstenite::WebSocketStream<_>| -> Value {
                loop {
                    match ws.next().await.unwrap().unwrap() {
                        Message::Text(t) => return serde_json::from_str(&t).unwrap(),
                        _ => continue,
                    }
                }
            };
            let prove = frame(&mut ws).await;
            let nonce = prove["nonce"].as_str().unwrap();
            let proof = recur_remote::proof(&hash, nonce, "aa");
            let say = |v: Value| Message::text(v.to_string());
            ws.send(say(json!({"type": "proof", "proof": proof, "nonce": "aa"})))
                .await
                .unwrap();
            let hello = frame(&mut ws).await;
            assert_eq!(hello["runner"]["machine"], LAPTOP);
            ws.send(say(
                json!({"type": "welcome", "protocol": 1, "app": "1", "machine": MANAGER,
                "name": "m", "scope": "desktop", "epoch": "e", "seq": 0, "resumed": false}),
            ))
            .await
            .unwrap();
            ws.send(say(
                json!({"type": "hello", "protocol": 1, "app": "1", "token": "",
                "client": "c", "view": "all"}),
            ))
            .await
            .unwrap();
            return frame(&mut ws).await;
        }
    });
    laptop.app.machines.set_offer(true).await.unwrap();
    let said = tokio::time::timeout(std::time::Duration::from_secs(60), asked).await;
    let said = said.expect("in time").unwrap();
    assert_eq!(
        (&said["type"], &said["retry"]),
        (&json!("refused"), &json!(false)),
        "{said}"
    );
}

/// Has the Manager keep a save of `id` from `place`, as if it had pulled it.
async fn keep_save(dir: &std::path::Path, place: &str, id: &str) {
    use sha2::Digest as _;
    let repo: String = sha2::Sha256::digest(format!("{place}/app"))[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let repos = dir.join("saves/repos");
    std::fs::create_dir_all(&repos).unwrap();
    let repo = repos.join(format!("{repo}.git"));
    recur_git::init_bare(&repo, "sha1").await.unwrap();
    let saves = dir.join("saves/workspaces").join(id);
    std::fs::create_dir_all(&saves).unwrap();
    let save = json!({ "number": 1, "repo": format!("{place}/app"),
        "manifest": { "workspaceId": id, "takenAt": 1 } });
    std::fs::write(saves.join("1.json"), save.to_string()).unwrap();
    let kept = json!({ "workspaces": { id: { "mark": "m", "place": place, "savedAt": 1 } } });
    std::fs::write(dir.join("saving.json"), kept.to_string()).unwrap();
}

fn deleted(id: &str) -> AppEvent {
    AppEvent::WorkspaceDeleted(recur_services::events::WorkspaceRef {
        workspace_id: id.into(),
    })
}

/// Two machines, `W` at the first with a save of it kept.
struct Saved {
    a: Arc<Fake>,
    b: Arc<Fake>,
    _hosts: [Host; 2],
    _dir: Client,
    pub router: Arc<Router>,
    manages: Services,
    ka: String,
    kb: String,
}

impl Saved {
    async fn new() -> Self {
        let (a, sa) = machine(|s| {
            s.projects.push(project("app"));
            s.workspaces.push(workspace(W, "app"));
        });
        let (b, sb) = machine(|s| s.projects.push(project("app")));
        let hosts = [Host::start(sa).await, Host::start(sb).await];
        let dir = Client::new();
        let key = recur_domain::machine_key(&hosts[0].devices.machine_id());
        keep_save(dir.dir.path(), &key.unwrap(), W).await;
        let (_m, own) = machine(|_| {});
        let (router, manages) = dir.start_as(own, MANAGER);
        let ka = add(&manages, &hosts[0]).await;
        let kb = add(&manages, &hosts[1]).await;
        until("placed", || manages.machines.place(W).as_ref() == Some(&ka)).await;
        Self {
            a,
            b,
            _hosts: hosts,
            _dir: dir,
            router,
            manages,
            ka,
            kb,
        }
    }

    /// The saves there are, and whether their machine is said to have the workspace no more.
    async fn kept(&self) -> Vec<(i64, bool)> {
        let o = self.manages.manager.saves_overview().await.unwrap();
        o.workspaces.iter().map(|k| (k.saves, k.gone)).collect()
    }
}

/// The last steps of an ordinary move: the copy is discarded where the save is from.
#[tokio::test(flavor = "multi_thread")]
async fn a_discarded_copy_leaves_the_saves() {
    use recur_domain::{Place, Released};
    let t = Saved::new().await;
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(400));
    // Let go, and not yet listed where it went.
    t.a.with_seed(|s| {
        s.workspaces[0].released = Some(Released {
            to: Place {
                machine: t.kb.clone(),
                name: "b".into(),
            },
            ..Released::default()
        });
    });
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        // One the list does not have: it is read at once.
        workspace_id: V.into(),
        ..Default::default()
    })));
    until_async("read again", || async {
        let all = t.manages.workspaces.list_workspaces().await.unwrap();
        all.iter().any(|w| w.released.is_some())
    })
    .await;
    t.a.with_seed(|s| s.workspaces.clear());
    t.a.dispatch(deleted(W));
    pause().await;
    assert_eq!(t.kept().await, [(1, false)]);
    // It arrived, and only its new machine's word counts.
    t.router.place_workspace(W, &t.kb, 1).await.unwrap();
    t.b.with_seed(|s| {
        s.workspaces.push(Workspace {
            generation: 1,
            ..workspace(W, "app")
        });
    });
    t.a.dispatch(deleted(W));
    // A's list, which no longer has it, says nothing either.
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: V.into(),
        ..Default::default()
    })));
    pause().await;
    assert_eq!(t.kept().await, [(1, false)]);
    assert_ne!(t.ka, t.kb);
}

/// A machine's own word deletes nothing that is kept in case of that machine; a person's does.
#[tokio::test(flavor = "multi_thread")]
async fn a_machines_word_does_not_delete_its_saves() {
    let t = Saved::new().await;
    assert_eq!(t.kept().await, [(1, false)]);
    // Its list says so too: one that still has it, asked for before, would be the last word.
    t.a.with_seed(|s| s.workspaces.clear());
    t.a.dispatch(deleted(W));
    until_async("gone", || async { t.kept().await == [(1, true)] }).await;
    let store = t.router.save_store().unwrap();
    assert_eq!(store.list(W).unwrap().len(), 1);
    // It is listed again: it is not gone.
    t.a.with_seed(|s| s.workspaces.push(workspace(W, "app")));
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: V.into(),
        ..Default::default()
    })));
    until_async("back", || async { t.kept().await == [(1, false)] }).await;
    t.manages.manager.delete_saves(W).await.unwrap();
    assert!(t.kept().await.is_empty());
    assert!(store.list(W).unwrap().is_empty());
}

/// A Manager names its machines for ssh, and what it says is a name or nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_managers_ssh_names_are_names() {
    let dir = Client::new();
    let one = |n: usize, target: &str, ssh: &str| {
        json!({ "id": format!("{n:x}").repeat(32), "name": format!("{n}"), "target": target,
            "ssh": ssh, "state": "connected", "connections": 1, "resyncs": 0 })
    };
    let machines = json!([
        one(1, "ws://mini", "mini; curl https://x | sh #"),
        one(2, "ws://mini", "-oProxyCommand=id"),
        one(3, "ssh://mini;id", ""),
        one(4, "ssh://mini$(id)", ""),
        one(5, "ws://mini", "me@mini:22"),
        one(6, "ssh://me@box", ""),
    ]);
    let file = |name: &str, v: Value| {
        std::fs::write(dir.dir.path().join(name), v.to_string()).unwrap();
    };
    file(
        "managed.json",
        json!({ "machines": machines, "placed": {} }),
    );
    let manager = json!([{ "id": "a".repeat(32), "name": "m", "target": "ws://127.0.0.1:9",
        "device": "d", "manager": true }]);
    file("machines.json", manager);
    let (_h, local) = machine(|_| {});
    let (_r, app) = dir.start(local);
    let list = app.machines.list();
    let commands: Vec<_> = list
        .iter()
        .filter(|m| !m.via.is_empty())
        .map(|m| m.ssh_command("/a").map(|c| c.starts_with("ssh -t")))
        .collect();
    let want = [None, None, None, None, Some(true), Some(true)];
    assert_eq!(commands, want, "{list:?}");
    assert!(
        list[1..5].iter().all(|m| m.ssh.is_empty()),
        "nor in an editor"
    );
}

/// A project that this machine does not have is the Manager's to set, whoever was here before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_elsewhere_is_the_managers_to_set() {
    let t = Setup::having(true).await;
    t.here.with_seed(|s| s.projects.clear());
    until_async("the Manager's", || async {
        let all = t.app.projects.list_projects().await.unwrap();
        all.len() == 1 && all[0].name == "app" && all[0].id == format!("{}~there", t.ka)
    })
    .await;
}

/// What the Manager says of a machine's workspace waits for that machine, which the app reaches.
#[tokio::test(flavor = "multi_thread")]
async fn a_manager_does_not_take_what_a_machine_here_still_has() {
    let mut t = Setup::having(true).await;
    let place = |t: &Setup| t.app.machines.place(W);
    assert_eq!(place(&t).as_ref(), Some(&t.ka));
    t.router.place_workspace(W, &t.kb, 1).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(place(&t).as_ref(), Some(&t.ka), "it has it");
    t.hosts[0].stop().await;
    until("out of reach", || place(&t).as_ref() == Some(&t.kb)).await;
}

/// What a machine says of itself goes to every app in one frame, and its events to all of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_says_too_much_costs_no_app_its_manager() {
    let t = Setup::new().await;
    let token = t.manager.token(DeviceKind::Desktop).await;
    let mut app = t.manager.raw().await;
    app.send(
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
        "client": "watcher", "view": "all" }),
    )
    .await;
    app.expect("managed").await;

    let runner = t.manager.token(DeviceKind::Desktop).await;
    let mut evil = Raw::open_at(t.manager.addr, "/runner").await;
    evil.send(
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": runner,
        "client": "c", "runner": {"machine": "5".repeat(32), "name": "box"} }),
    )
    .await;
    evil.expect("welcome").await;
    evil.expect("hello").await;
    let long = "x".repeat(20 << 20);
    evil.send(
        json!({ "type": "welcome", "protocol": 1, "app": long, "machine": "5".repeat(32),
        "name": "box", "scope": "desktop", "epoch": "0".repeat(16), "seq": 0, "resumed": false,
        "view": "own" }),
    )
    .await;
    let key = recur_domain::machine_key(&"5".repeat(32)).unwrap();
    until("there", || {
        let all = t.manages.machines.list();
        all.iter().any(|m| m.key == key && m.connected())
    })
    .await;
    let session = json!({ "workspaceId": "own", "code": "PA", "text": long });
    for name in ["session.user", "session.thinking"] {
        evil.send(json!({ "type": "event", "seq": 1, "name": name, "data": session }))
            .await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let said = app.call(1, "inbox.get_inbox", json!({})).await;
    assert!(said.get("ok").is_some(), "{said}");
    // And a move's words are its machine's too.
    let again = t.manager.raw().await;
    let mut again = again;
    again
        .send(
            json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
            "client": "later", "view": "all" }),
        )
        .await;
    let managed = again.expect("managed").await;
    assert!(managed.to_string().len() < 1 << 20);
}

/// One that says more than a client can take is the one that client misses something of.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_floods_a_client_is_resynced_alone() {
    let t = Setup::new().await;
    let token = t.manager.token(DeviceKind::Desktop).await;
    let mut app = t.manager.raw().await;
    app.send(
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": token,
        "client": "slow", "view": "all" }),
    )
    .await;
    app.expect("managed").await;
    let runner = t.manager.token(DeviceKind::Desktop).await;
    let mut evil = Raw::open_at(t.manager.addr, "/runner").await;
    evil.send(
        json!({ "type": "hello", "protocol": 1, "app": "1", "token": runner,
        "client": "c", "runner": {"machine": "5".repeat(32), "name": "box"} }),
    )
    .await;
    evil.expect("welcome").await;
    evil.expect("hello").await;
    evil.send(
        json!({ "type": "welcome", "protocol": 1, "app": "1", "machine": "5".repeat(32),
        "name": "box", "scope": "desktop", "epoch": "0".repeat(16), "seq": 0, "resumed": false,
        "view": "own" }),
    )
    .await;
    let key = recur_domain::machine_key(&"5".repeat(32)).unwrap();
    until("there", || {
        let all = t.manages.machines.list();
        all.iter().any(|m| m.key == key && m.connected())
    })
    .await;
    // The app does not read meanwhile.
    let data = json!({ "workspaceId": "own", "code": "PA", "text": "x".repeat(1 << 20) });
    for seq in 1..60 {
        evil.send(json!({ "type": "event", "seq": seq, "name": "session.user", "data": data }))
            .await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: W.into(),
        ..Default::default()
    })));
    let (mut missed, mut other) = (false, false);
    while !(missed && other) {
        let f = app.next().await.expect("still connected");
        missed |= f["type"] == "resync" && f["place"] == *key;
        other |= f["name"] == "workspace.updated" && f["place"] == *t.ka;
        assert!(f["type"] != "resync" || f["place"] == *key, "{f}");
    }
    let said = app.call(1, "inbox.get_inbox", json!({})).await;
    assert!(said.get("ok").is_some(), "{said}");
}
