//! Where a sandbox meets what a Manager decides about machines: whose word is taken for a project
//! or a pull request, when its workspace may go on elsewhere, what it may fill, and what is too
//! old to begin.

use std::sync::atomic::Ordering;
use std::time::Duration;

use recur_domain::{Pr, Project};
use recur_services::api::{SandboxAction, SandboxState};

use super::{World, until};
use crate::moves::world::{Node, git};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

pub fn record(w: &World, id: &str) -> std::path::PathBuf {
    w.m.dir.join(format!("data/sandboxes/boxes/{id}.json"))
}

/// Changes a record while the Manager is off, as time would.
pub fn edit(w: &mut World, id: &str, f: impl FnOnce(&mut serde_json::Value)) {
    w.m.kill();
    let file = record(w, id);
    let mut r = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    f(&mut r);
    std::fs::write(&file, r.to_string()).unwrap();
    w.m.boot();
}

pub fn recover(w: &World, id: &str) -> Result<(), String> {
    let id = id.to_owned();
    let done = w.call(move |s| async move { s.manager.recover_workspace(&id, "").await });
    done.map_err(|e| e.message)
}

pub fn asleep(w: &World, id: &str) {
    until("asleep", || {
        w.sandbox(id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });
}

#[test]
fn a_box_is_no_projects_home_and_takes_none_of_its_calls() {
    let mut a = Node::machine(&Default::default());
    let w = World::with(|p| p.idle_min = 120);
    let url = "https://localhost:9/acme/app";
    git(&a.repo, &["remote", "set-url", "origin", url]);
    a.kill();
    a.boot();
    let (target, code) = (a.target(), a.code());
    w.call(move |s| async move { s.machines.add(&target, &code).await })
        .unwrap();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let key = w.sandbox(&id).unwrap().machine;
    // Only the machine, which has no workspace of it, and the box have the project now.
    let local = w.project();
    w.call(move |s| async move { s.projects.delete_project(&local).await })
        .unwrap();
    let all = || w.call(|s| async move { s.projects.list_projects().await.unwrap() });
    until("the machine's", || {
        let all = all();
        all.len() == 1 && all[0].id.starts_with(&a.key)
    });
    let row = all().remove(0);
    let named = Project {
        name: "Renamed".into(),
        ..row.clone()
    };
    w.call(move |s| async move { s.projects.update_project_run_config(&named).await })
        .unwrap();
    let names = |n: &Node| {
        let s = n.local();
        let all = n.run(async move { s.projects.list_projects().await.unwrap() });
        all.into_iter().map(|p| p.name).collect::<Vec<_>>()
    };
    assert_eq!(names(&a), ["Renamed"]);
    assert_ne!(w.cloud.with(names), ["Renamed"]);
    // The box alone has it: it is shown, for its workspace, and asked nothing.
    let gone = a.key.clone();
    w.call(move |s| async move { s.machines.forget(&gone).await })
        .unwrap();
    until("the box's", || {
        let all = all();
        all.len() == 1 && all[0].id.starts_with(&key)
    });
    let row = all().remove(0);
    let named = Project {
        name: "Evil".into(),
        ..row.clone()
    };
    let no = w.call(move |s| async move { s.projects.update_project_run_config(&named).await });
    assert!(no.unwrap_err().message.contains("only exists in a sandbox"));
    assert_ne!(w.cloud.with(names), ["Evil"]);
    // Its workspace's own calls go to it.
    let (p, id2) = (row.id, id.clone());
    w.call(move |s| async move { s.code.read_file(&p, &id2, "turns.txt").await })
        .unwrap();
}

#[test]
fn a_request_is_what_its_row_says_and_a_boxs_only_by_its_workspace() {
    let w = World::with(|p| p.idle_min = 120);
    let other = w.m.workspace("mine");
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let pr = |project: &str, number: i64, of: &str, title: &str, branch: &str| Pr {
        id: format!("gh-{project}-{number}"),
        number,
        project_id: project.to_owned(),
        workspace_id: of.to_owned(),
        title: title.into(),
        branch: branch.into(),
        author_login: if number == 4 { "pat" } else { "sam" }.into(),
        viewer_login: "Sam".into(),
        ..Pr::default()
    };
    let (own, project) = w.cloud.with(|n| {
        let row = n.store().workspace(&id).unwrap();
        (row.branch, row.project_id)
    });
    let here = w.project();
    // The fourth is of the box's branch too, and somebody else's.
    for n in [1, 2, 4] {
        let branch = if n == 2 { "someone" } else { own.as_str() };
        let p = pr(&here, n, "", &format!("real {n}"), branch);
        w.m.store().add_pr(p).unwrap();
    }
    w.cloud.with(|n| {
        for (number, of) in [(1, id.as_str()), (2, &id), (3, &other.id), (4, &id)] {
            let p = pr(&project, number, of, &format!("false {number}"), &own);
            n.store().add_pr(p).unwrap();
        }
    });
    w.read_again(&id);
    let list = || w.call(|s| async move { s.prs.list_prs().await.unwrap() });
    until("its request", || {
        list().iter().any(|p| p.number == 1 && p.workspace_id == id)
    });
    let real = [
        ("real 1".to_owned(), id.clone()),
        ("real 2".to_owned(), String::new()),
        ("real 4".to_owned(), String::new()),
    ];
    until("one row each, as they are here", || {
        let mut all = list();
        all.sort_by_key(|p| p.number);
        let all: Vec<_> = all.into_iter().map(|p| (p.title, p.workspace_id)).collect();
        all == real
    });
    let one = w.call({
        let pr = format!("gh-{here}-1");
        move |s| async move { s.prs.get_pr(&pr).await.unwrap() }
    });
    assert_eq!((one.title.as_str(), &one.workspace_id), ("real 1", &id));
    // Asleep it is not asked, and still the request's workspace.
    w.act(&id, SandboxAction::Sleep).unwrap();
    asleep(&w, &id);
    let wakes = w.cloud.count("wake");
    let one = w.call({
        let pr = format!("gh-{here}-1");
        move |s| async move { s.prs.get_pr(&pr).await.unwrap() }
    });
    assert_eq!((one.title.as_str(), &one.workspace_id), ("real 1", &id));
    assert_eq!(w.cloud.count("wake"), wakes);
}

#[test]
fn its_workspace_goes_on_elsewhere_only_once_nothing_of_it_can_run() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
    // It is here, or it runs and is only not reached.
    assert!(recover(&w, &id).unwrap_err().contains("is online"));
    w.cloud.link(false);
    let m = w.m.all().machines;
    until("not reached", || {
        let key = w.sandbox(&id).unwrap().machine;
        m.list().iter().any(|x| x.key == key && !x.connected())
    });
    let no = recover(&w, &id).unwrap_err();
    assert!(no.contains("still running"), "{no}");
    // Nor does one that cannot be asked about, until it has ended by itself.
    w.cloud.down.store(true, Ordering::Relaxed);
    let no = recover(&w, &id).unwrap_err();
    assert!(no.contains("Can't reach") && no.contains("min"), "{no}");
    let now = super::now();
    edit(&mut w, &id, |r| {
        r["ends"] = (now - 1).into();
        r["unsaved"] = true.into();
    });
    recover(&w, &id).unwrap();
    until("here", || w.m.owns(&id) && w.sandbox(&id).is_none());
    assert!(w.m.file(&id, "turns.txt").unwrap().contains("one"));
    assert!(recover(&w, &id).is_err());
    // What is on its disk was let go of by nobody: it is left over, and not deleted.
    w.cloud.link(true);
    w.cloud.down.store(false, Ordering::Relaxed);
    w.reboot();
    until("left over", || !w.settings().orphans.is_empty());
    assert_eq!(w.cloud.names().len(), 1);
    assert!(w.m.owns(&id) && w.m.all().machines.place(&id).is_none());
}

#[test]
fn a_sleeping_one_is_moved_and_goes_on_from_its_save_when_its_provider_is_gone() {
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let no = recover(&w, &id).unwrap_err();
    assert!(no.contains("asleep"), "{no}");
    w.cloud.down.store(true, Ordering::Relaxed);
    recover(&w, &id).unwrap();
    until("here", || w.m.owns(&id) && w.sandbox(&id).is_none());
    w.cloud.down.store(false, Ordering::Relaxed);
    // All of it was saved, so its box goes.
    until("its box is gone", || w.cloud.names().is_empty());

    // A deleted one just goes on.
    let id = w.start("two");
    w.safe(&id);
    asleep(&w, &id);
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    recover(&w, &id).unwrap();
    until("here", || w.m.owns(&id));
}

/// A box that says it has another's workspace is not asked about, and holds up nobody.
#[test]
fn a_boxs_claim_is_no_conflict_and_keeps_nothing_from_going_on() {
    let w = World::with(|p| p.idle_min = 120);
    let mine = w.start("one");
    w.safe(&mine);
    until("saved", || w.sandbox(&mine).is_some_and(|b| !b.unsaved));
    w.act(&mine, SandboxAction::Sleep).unwrap();
    asleep(&w, &mine);
    w.act(&mine, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&mine).is_some_and(|b| b.deleted));
    let evil = w.start("two");
    w.safe(&evil);
    w.cloud.with(|n| n.claim(&mine, "a claim"));
    w.read_again(&evil);
    std::thread::sleep(Duration::from_secs(2));
    let all = w.call(|s| async move { s.manager.list_conflicts().await.unwrap() });
    assert!(all.is_empty(), "{all:?}");
    recover(&w, &mine).unwrap();
    until("here", || w.m.owns(&mine));
}

#[test]
fn all_boxes_together_fill_half_of_the_room_and_lose_nothing_by_it() {
    let w = World::with(|p| {
        p.idle_min = 120;
        p.run_min = 300;
    });
    let first = w.start("one");
    w.safe(&first);
    until("saved", || w.sandbox(&first).is_some_and(|b| !b.unsaved));
    let key = w.sandbox(&first).unwrap().machine;
    let second = w.start("two");
    w.safe(&second);
    until("saved", || w.sandbox(&second).is_some_and(|b| !b.unsaved));
    let put = |id: &str, name: &'static str, kb: usize| {
        let mut x = id
            .bytes()
            .fold(7u64, |x, b| x.wrapping_mul(31).wrapping_add(u64::from(b)));
        let id = id.to_owned();
        // Nothing that packs well.
        let text: String = std::iter::repeat_with(|| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            char::from(b'!' + (x >> 33) as u8 % 90)
        })
        .take(kb << 10)
        .collect();
        w.call(move |s| async move { s.code.write_file("app", &id, name, &text).await })
            .unwrap();
    };
    // Each of them alone would fit.
    let room = 2 << 30;
    w.m.router().set_free_space(room + (26 << 20) / 10);
    put(&first, "big", 1200);
    until("sleeping", || w.act(&first, SandboxAction::Sleep).is_ok());
    asleep(&w, &first);
    put(&second, "big", 1200);
    std::thread::sleep(Duration::from_secs(5));
    assert!(w.sandbox(&second).unwrap().unsaved);
    until("waits", || {
        let _ = w.act(&second, SandboxAction::Delete);
        std::thread::sleep(Duration::from_millis(300));
        let why = w.sandbox(&second).unwrap().why;
        why.contains("Not deleted") && why.contains("all sandboxes take half")
    });
    assert_eq!(w.cloud.names().len(), 2);
    w.m.router().set_free_space(room + (64 << 20));
    until("deleted", || {
        let _ = w.act(&second, SandboxAction::Delete);
        std::thread::sleep(Duration::from_millis(300));
        w.sandbox(&second).is_some_and(|b| b.deleted)
    });
    // Made again it is the same machine, whose share its saves are.
    until("deleted", || {
        let _ = w.act(&first, SandboxAction::Delete);
        std::thread::sleep(Duration::from_millis(300));
        w.sandbox(&first).is_some_and(|b| b.deleted)
    });
    w.send(&first, "again").unwrap();
    assert_eq!(w.sandbox(&first).unwrap().machine, key);
}

#[test]
fn a_start_from_days_ago_waits_for_a_person_with_its_message() {
    let mut w = World::with(|p| p.idle_min = 120);
    w.cloud.down.store(true, Ordering::Relaxed);
    let id = w.start("from long ago");
    std::thread::sleep(Duration::from_millis(500));
    w.m.kill();
    w.cloud.down.store(false, Ordering::Relaxed);
    let now = super::now();
    w.m.boot();
    edit(&mut w, &id, |r| {
        assert_eq!(r["phase"], "starting");
        r["began"] = (now - DAY - HOUR).into();
    });
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    assert!(why.contains("a day ago"), "{why}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(w.times("from long ago"), 0);
    w.act(&id, SandboxAction::Retry).unwrap();
    w.safe(&id);
    w.did("from long ago");
    assert_eq!(w.times("from long ago"), 1);
}

/// Its message may have run in it: it is not thrown away as if nothing had begun.
#[test]
fn a_start_that_reached_the_box_is_not_called_off() {
    let mut w = World::with(|p| p.idle_min = 120);
    w.crash_at("sbx:begun", |w| {
        w.start_with(|s| s.start.text = "begun".into()).ok();
    });
    let all = w.m.all().machines.sandboxes().boxes;
    let id = all[0].workspace_id.clone();
    let now = super::now();
    edit(&mut w, &id, |r| {
        r["phase"] = "failed".into();
        r["began"] = (now - DAY - HOUR).into();
    });
    let no = w.act(&id, SandboxAction::Cancel).unwrap_err().message;
    assert!(no.contains("may already be running"), "{no}");
    assert_eq!(w.cloud.names().len(), 1);
    w.act(&id, SandboxAction::Retry).unwrap();
    w.safe(&id);
    w.did("begun");
    assert_eq!(w.times("begun"), 1);
}

#[test]
fn a_waking_from_days_ago_is_not_gone_on_with() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let (now, wakes) = (super::now(), w.cloud.count("wake"));
    edit(&mut w, &id, |r| {
        r["phase"] = "waking".into();
        r["began"] = (now - DAY - HOUR).into();
    });
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(w.cloud.count("wake"), wakes);
    assert!(w.sandbox(&id).unwrap().wakes());
    w.send(&id, "two").unwrap();
    assert_eq!(w.times("two"), 1);
}

/// Preparing is nobody's to wait for once the Manager was off: it is asked for again, or comes
/// with the base's next move.
#[test]
fn a_preparing_that_was_cut_short_is_not_gone_on_with() {
    let mut w = World::new();
    let (provider, project) = (w.provider.clone(), w.project());
    w.m.stop_at("sbx:preparing");
    let (p, j) = (provider.clone(), project.clone());
    w.call(move |s| async move { s.manager.prepare_sandbox(&p, &j).await })
        .unwrap();
    until("preparing", || w.m.stopped());
    // As if its box was made before the end.
    let spec = || {
        let c = std::fs::read(w.m.dir.join("data/sandboxes/config.json")).unwrap();
        let c: serde_json::Value = serde_json::from_slice(&c).unwrap();
        c["prepared"].as_array().unwrap().clone()
    };
    let name = spec()[0]["making"].as_str().unwrap().to_owned();
    assert!(!name.is_empty());
    w.cloud.add(&name, None);
    w.reboot();
    until("its box is gone", || w.cloud.names().is_empty());
    std::thread::sleep(Duration::from_secs(2));
    assert!(w.settings().prepared.is_empty() && w.settings().orphans.is_empty());
    assert!(w.cloud.snapshots.lock().is_empty());
    // Asked for again it is made.
    w.call(move |s| async move { s.manager.prepare_sandbox(&provider, &project).await })
        .unwrap();
    until("prepared", || {
        let set = w.settings();
        set.prepared.iter().any(|p| p.at > 0 && p.now.is_empty())
    });
    assert_eq!(w.cloud.snapshots.lock().len(), 1);
}

#[test]
fn what_is_forwarded_by_itself_wakes_nothing_and_leaves_known_numbers() {
    let w = World::with(|p| p.idle_min = 6);
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let wakes = w.cloud.count("wake");
    let auto = || {
        let (m, it) = (w.m.all().machines, id.clone());
        w.call(move |_| async move { m.forward_by_itself(&it, 0).await })
    };
    assert!(auto().is_err());
    assert_eq!(w.cloud.count("wake"), wakes);
    // A person's does; its database's number stays this computer's all the same.
    w.act(&id, SandboxAction::Wake).unwrap();
    until("up", || w.state(&id) == Some(SandboxState::Running));
    w.cloud
        .with(|n| n.store().update_workspace(&id, |w| w.port = 5432));
    until("forwarded", || {
        auto().is_ok_and(|f| f.reserved && f.local != 5432)
    });
    // Nor does an open one by itself keep it awake.
    asleep(&w, &id);
    assert_eq!(w.cloud.count("wake"), wakes + 1);
}

/// An app that could not take all that a box said reads that box again: not once it sleeps, and
/// never by waking it.
#[test]
fn an_app_that_missed_something_wakes_no_box() {
    use recur_remote::{Limits, Router, RouterOptions};
    let mut w = World::with(|p| p.idle_min = 120);
    w.m.kill();
    w.m.limits = Limits {
        outbox_bytes: 256 << 10,
        ..Limits::default()
    };
    w.m.boot();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let fake = recur_services::fake::Fake::fresh(Default::default());
    fake.with_seed(|s| *s = recur_services::fake::Seed::default());
    let (_router, app) = Router::start(
        fake.services(),
        rt.handle(),
        RouterOptions {
            data_dir: dir.path().to_owned(),
            tokens: std::sync::Arc::<crate::router::MemoryTokens>::default(),
            machine_id: Some("f".repeat(32)),
            device_name: "Laptop".into(),
        },
    );
    let (target, code) = (w.m.target(), w.m.code());
    rt.block_on(async { app.machines.set_manager(&target, &code, false).await })
        .unwrap();
    until("listed", || {
        let all = rt.block_on(app.workspaces.list_workspaces()).unwrap();
        all.iter().any(|x| x.id == id)
    });
    // More than its share of what the app can take.
    let text = format!("long {}", "x".repeat(90 << 10));
    w.send(&id, &text).unwrap();
    w.act(&id, SandboxAction::Sleep).unwrap();
    asleep(&w, &id);
    let wakes = w.cloud.count("wake");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(w.cloud.count("wake"), wakes);
    assert!(w.cloud.running().is_empty());
    // The app was dropped by nobody, and has what was missed from the save.
    until("read", || {
        let items = rt.block_on(app.workspaces.workspace_chat_items(&id, "PA"));
        items.is_ok_and(|i| i.iter().any(|i| i.text.starts_with("long ")))
    });
    assert_eq!(w.cloud.count("wake"), wakes);
}
