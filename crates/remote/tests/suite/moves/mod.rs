//! Moving and recovering workspaces, on real engines.

mod hostile;
pub mod liar;
mod model;
pub mod world;

use std::time::Duration;

use recur_services::api::MoveStep;
use world::{World, git, origin_moves, send, until, until_seen};

fn permanent(w: &World, at: &str, goal: &str) -> String {
    let n = w.node(at);
    let ws = n.workspace(goal);
    let s = n.local();
    let id = n.run(async move { s.saves.make_permanent(&ws.id).await.unwrap().id });
    until("the Manager lists it", || {
        let (s, id) = (w.m.all(), id.clone());
        w.m.run(async move {
            let all = s.workspaces.list_workspaces().await.unwrap();
            all.iter().any(|x| x.id == id)
        })
    });
    id
}

/// A workspace on a machine that is no sandbox opens its pull request there, as before.
#[test]
fn a_machines_pull_request_is_its_own() {
    let w = World::new();
    let id = permanent(&w, "alpha", "review me");
    let wt = std::path::PathBuf::from(w.a.row(&id).unwrap().worktree_path);
    std::fs::write(wt.join("change"), "c\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "A change"]);
    let (s, id2) = (w.m.all(), id.clone());
    w.m.run(async move { s.workspaces.open_workspace_pr(&id2, false).await })
        .unwrap();
    let theirs = w.a.store().prs();
    assert!(theirs.iter().any(|p| p.workspace_id == id), "{theirs:?}");
    assert!(w.m.store().prs().is_empty());
}

/// A workspace on a machine that is no sandbox updates with its base by its own fetch, as before.
#[test]
fn a_machine_fetches_its_own_base() {
    let w = World::new();
    let id = permanent(&w, "alpha", "keep up");
    let a = w.node("alpha");
    let moved = origin_moves(&a.repo, &a.dir, "upstream.txt");
    let (s, id2) = (w.m.all(), id.clone());
    let up =
        w.m.run(async move { s.workspaces.update_workspace_with_base(&id2, "merge").await });
    assert_eq!(up.unwrap().status, "updated");
    let wt = std::path::PathBuf::from(a.row(&id).unwrap().worktree_path);
    assert!(wt.join("upstream.txt").is_file());
    let at_manager = std::process::Command::new("git")
        .args(["cat-file", "-e", &moved])
        .current_dir(&w.m.repo)
        .status()
        .unwrap();
    assert!(!at_manager.success(), "nothing was carried by the Manager");
}

#[test]
fn a_workspace_goes_round_every_machine() {
    let w = World::new();
    let id = permanent(&w, "alpha", "tour");
    w.a.send(&id, "one").unwrap();
    let wt = w.a.row(&id).unwrap().worktree_path;
    std::fs::write(format!("{wt}/staged"), "s\n").unwrap();
    git(wt.as_ref(), &["add", "staged"]);
    std::fs::write(format!("{wt}/loose"), "l\n").unwrap();
    let mut said = vec!["one".to_owned()];
    let mut generation = 0;
    for (n, to) in ["beta", "manager", "alpha", "manager", "beta", "alpha"]
        .into_iter()
        .enumerate()
    {
        w.start(&id, to, false).unwrap();
        assert_eq!(w.over(&id), None, "to {to}");
        w.at(&id, to);
        w.clean(&id, to);
        generation += 1;
        assert_eq!(w.node(to).row(&id).unwrap().generation, generation);
        let text = format!("turn {n}");
        w.node(to).send(&id, &text).unwrap();
        said.push(text);
        assert_eq!(
            w.node(to).file(&id, "turns.txt").unwrap(),
            said.join("\n") + "\n"
        );
        assert_eq!(w.node(to).file(&id, "staged").unwrap(), "s\n");
        assert_eq!(w.node(to).file(&id, "loose").unwrap(), "l\n");
    }
    let ran: Vec<String> = w.turns.lock().iter().map(|(_, t)| t.clone()).collect();
    assert_eq!(ran, said, "each turn ran once");
}

/// Away from this machine and back again: the copy it leaves here goes, and the client does not
/// hear that the workspace did.
#[test]
fn the_copy_left_here_is_not_the_workspace() {
    let w = World::new();
    let id = permanent(&w, "alpha", "back");
    w.start(&id, "manager", false).unwrap();
    assert_eq!(w.over(&id), None);
    w.clean(&id, "manager");
    let mut events = w.m.all().subscribe();
    w.start(&id, "alpha", false).unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "alpha");
    w.clean(&id, "alpha");
    while let Ok(ev) = events.try_recv() {
        if let recur_services::AppEvent::WorkspaceDeleted(d) = ev {
            assert_ne!(d.workspace_id, id, "the client was told it is gone");
        }
    }
}

#[test]
fn an_old_id_is_made_permanent_first() {
    let w = World::new();
    let ws = w.a.old_workspace("old");
    let s = w.m.all();
    let mut shown = String::new();
    until("listed", || {
        let s = s.clone();
        let all =
            w.m.run(async move { s.workspaces.list_workspaces().await.unwrap() });
        let old = all.into_iter().find(|x| x.id.ends_with(&ws.id));
        shown = old.map(|x| x.id).unwrap_or_default();
        !shown.is_empty()
    });
    let id = w.start(&shown, "beta", false).unwrap();
    assert!(recur_domain::is_permanent(&id) && id != ws.id);
    assert_eq!(w.over(&id), None);
    w.at(&id, "beta");
    w.clean(&id, "beta");
}

#[test]
fn it_waits_for_the_turn_and_can_be_called_off() {
    let w = World::new();
    let id = permanent(&w, "alpha", "busy");
    *w.a.pace.lock() = Duration::from_secs(600);
    let (s, id2) = (w.a.local(), id.clone());
    let turn = w.a.spawn(async move { send(&s, &id2, "long").await });
    until("it runs", || !w.turns.lock().is_empty());
    w.start(&id, "beta", false).unwrap();
    until("it waits", || {
        w.moving(&id).is_some_and(|m| m.step == MoveStep::Turn)
    });
    assert!(w.start(&id, "manager", false).is_err(), "one at a time");
    assert!(w.moving(&id).unwrap().can_cancel);
    w.cancel(&id).unwrap();
    until("off", || w.moving(&id).is_none());
    w.at(&id, "alpha");
    w.clean(&id, "alpha");
    *w.a.pace.lock() = Duration::ZERO;
    until("the turn ends", || turn.is_finished());
    *w.a.pace.lock() = Duration::from_secs(600);
    // Again, and this time it goes.
    let (s, id2) = (w.a.local(), id.clone());
    let turn = w.a.spawn(async move { send(&s, &id2, "again").await });
    until("it runs", || w.turns.lock().len() == 2);
    w.start(&id, "beta", false).unwrap();
    until("it waits again", || {
        w.moving(&id).is_some_and(|m| m.step == MoveStep::Turn)
    });
    *w.a.pace.lock() = Duration::ZERO;
    assert_eq!(w.over(&id), None);
    until("the turn ended", || turn.is_finished());
    w.at(&id, "beta");
    assert_eq!(w.b.file(&id, "turns.txt").unwrap(), "long\nagain\n");
}

/// Two clients ask at the same moment: one move begins, and who asked for the other is told.
#[test]
fn asked_twice_at_once_it_moves_once() {
    let w = World::new();
    let id = permanent(&w, "alpha", "twice");
    let (s, key, id2) = (w.m.all(), w.b.key.clone(), id.clone());
    let asked = w.m.run(async move {
        let asks = (0..8).map(|n| {
            let (s, id) = (s.clone(), id2.clone());
            let to = if n % 2 == 0 {
                key.clone()
            } else {
                String::new()
            };
            tokio::spawn(async move { s.manager.move_workspace(&id, &to, false).await })
        });
        let all: Vec<_> = asks.collect();
        let mut begun = 0;
        for a in all {
            begun += usize::from(a.await.unwrap().is_ok());
        }
        begun
    });
    assert_eq!(asked, 1);
    assert_eq!(w.over(&id), None);
    assert_eq!(w.owners(&id).len(), 1);
}

const POINTS: &[(&str, &str)] = &[
    ("manager", "move:start"),
    ("manager", "move:project"),
    ("manager", "move:pulled"),
    ("manager", "move:sent"),
    ("manager", "move:carried"),
    ("manager", "move:held"),
    ("manager", "move:final"),
    ("manager", "move:release"),
    ("manager", "move:released"),
    ("manager", "move:activate"),
    ("manager", "move:activated"),
    ("alpha", "take:rows"),
    ("alpha", "release:checked"),
    ("alpha", "release:before"),
    ("alpha", "release:after"),
    ("alpha", "discard:before"),
    ("alpha", "discard:rows"),
    ("beta", "prepare:restore"),
    ("beta", "prepare:restored"),
    ("beta", "prepare:done"),
    ("beta", "activate:before"),
    ("beta", "activate:after"),
];

/// Each machine is killed at each step. The move is finished or undone by itself, and at no
/// moment do two machines have the workspace. `RECUR_MOVE_FAULTS=all` for all of it.
#[test]
fn killed_anywhere_it_is_finished_by_the_journal() {
    let all = std::env::var("RECUR_MOVE_FAULTS").is_ok();
    let mut w = World::new();
    for (n, (who, point)) in POINTS.iter().enumerate() {
        for (d, dead) in ["manager", "alpha", "beta"].into_iter().enumerate() {
            if !all && (n % 3 != d || n % 2 == 1) {
                continue;
            }
            let what = format!("{who} at {point}, {dead} dies");
            let id = permanent(&w, "alpha", "killed");
            w.a.send(&id, "work").unwrap();
            w.node(who).stop_at(point);
            w.start(&id, "beta", false).unwrap();
            until(&what, || w.node(who).stopped());
            assert!(w.owners(&id).len() <= 1, "{what}");
            w.node_mut(dead).kill();
            assert!(w.owners(&id).len() <= 1, "{what}");
            if dead != *who {
                // The one that stands still is not coming back by itself.
                w.node_mut(who).kill();
                w.node_mut(who).boot();
            }
            w.node_mut(dead).boot();
            w.settled();
            assert!(w.owners(&id).len() <= 1, "{what}");
            let failed = w.over(&id);
            assert_eq!(failed, None, "{what}");
            w.at(&id, "beta");
            w.clean(&id, "beta");
            assert_eq!(w.b.file(&id, "turns.txt").unwrap(), "work\n", "{what}");
            let s = w.b.local();
            w.b.run(async move { s.workspaces.delete_workspace(&id).await.unwrap() });
        }
    }
}

fn saved(w: &World, id: &str) {
    let status = || {
        let (s, id) = (w.m.all(), id.to_owned());
        w.m.run(async move { s.manager.save_status(&id).await })
    };
    let saved = || status().is_ok_and(|s| s.saved_at != 0 && !s.behind);
    until_seen("a save", saved, || format!("{:?}", status()));
}

/// What the Manager has is written after it is said.
fn on_disk(w: &World, file: &str, what: &str) {
    let path = w.m.dir.join("data").join(file);
    until(file, || {
        std::fs::read_to_string(&path).is_ok_and(|s| s.contains(what))
    });
}

fn away(w: &World, name: &str) {
    let key = w.node(name).key.clone();
    until("away", || {
        let list = w.m.all().machines.list();
        list.iter().any(|m| m.key == key && !m.connected())
    });
}

/// What the Manager was asked to read of alpha by now is read.
fn read_of_alpha(w: &World) {
    use recur_services::AppEvent;
    let mut told = w.m.all().subscribe();
    let unread = Some(4242);
    let news = recur_services::events::InboxUpdated { unread };
    w.a.local().events().publish(AppEvent::InboxUpdated(news));
    w.m.run(async move {
        // It comes after its list, which comes after what was to be read before.
        loop {
            match told.recv().await.unwrap() {
                AppEvent::InboxUpdated(e) if e.unread == unread => return,
                _ => {}
            }
        }
    });
}

/// A machine is lost with the only checkout of its project. What was saved goes on elsewhere, and
/// what the machine has more is kept when it returns.
#[test]
fn a_lost_machines_workspace_goes_on_from_its_save() {
    let mut w = World::new();
    let solo = w.a.dir.join("solo");
    std::fs::create_dir(&solo).unwrap();
    git(&solo, &["init", "-q", "-b", "main"]);
    std::fs::write(solo.join("only.txt"), "only here\n").unwrap();
    git(&solo, &["add", "."]);
    git(&solo, &["commit", "-qm", "only"]);
    // The project is newer than the list the Manager has when the first save comes.
    read_of_alpha(&w);
    let (s, path) = (w.a.local(), solo.to_string_lossy().into_owned());
    let project = w.a.run(async move {
        let p = recur_domain::Project {
            name: "solo".into(),
            repo_path: path,
            base_branch: "main".into(),
            ..Default::default()
        };
        s.projects.add_project(&p).await.unwrap().id
    });
    let ws = w.a.workspace_of(&project, "alone");
    let id = ws.id.clone();
    w.a.send(&id, "saved work").unwrap();
    saved(&w, &id);
    assert!(w.recover(&id, "beta").is_err(), "its machine is there");
    w.a.kill();
    away(&w, "alpha");
    std::fs::write(format!("{}/later", ws.worktree_path), "after the save\n").unwrap();
    assert!(
        w.recover(&id, "alpha").is_err(),
        "it is the one that is away"
    );
    w.recover(&id, "beta").unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "beta");
    assert_eq!(w.b.file(&id, "turns.txt").unwrap(), "saved work\n");
    assert_eq!(w.b.file(&id, "only.txt").unwrap(), "only here\n");
    assert!(w.b.file(&id, "later").is_none());
    w.b.send(&id, "more").unwrap();

    // It returns: it is told, and its copy is for a person to decide about.
    w.a.boot();
    until("it learns", || !w.a.owns(&id));
    w.at(&id, "beta");
    let s = w.m.all();
    until("a copy", || s.machines.copies(&id).iter().any(|c| c.lost));
    assert!(w.a.send(&id, "no").is_err());
    let (s2, id2, key) = (s.clone(), id.clone(), w.a.key.clone());
    let kept =
        w.m.run(async move { s2.machines.end_copy(&id2, &key, true).await.unwrap() });
    assert_eq!(w.a.file(&kept, "later").unwrap(), "after the save\n");
    assert!(w.a.works(&kept) && w.b.works(&id));
}

/// A view polls what a save answers on its own executor, which is no tokio runtime.
#[test]
fn a_save_answers_a_caller_without_a_runtime() {
    let mut w = World::new();
    let id = permanent(&w, "alpha", "kept");
    w.a.send(&id, "saved work").unwrap();
    saved(&w, &id);
    w.a.kill();
    away(&w, "alpha");
    let s = w.m.all();
    let agents = futures::executor::block_on(s.agents.list_loop_agents(&id));
    assert!(agents.is_ok(), "{agents:?}");
}

#[test]
fn a_forgotten_machines_save_goes_on() {
    let w = World::new();
    let id = permanent(&w, "alpha", "forgotten");
    w.a.send(&id, "kept").unwrap();
    saved(&w, &id);
    let (s, key) = (w.m.all(), w.a.key.clone());
    w.m.run(async move { s.machines.forget(&key).await.unwrap() });
    w.recover(&id, "manager").unwrap();
    assert_eq!(w.over(&id), None);
    assert_eq!(w.m.file(&id, "turns.txt").unwrap(), "kept\n");
    assert!(w.m.works(&id));
}

/// The release is out and the destination is gone for good: the save it was released with goes on
/// where it came from.
#[test]
fn a_move_that_cannot_end_goes_on_from_its_save() {
    let mut w = World::new();
    let id = permanent(&w, "alpha", "stuck");
    w.a.send(&id, "work").unwrap();
    w.m.stop_at("move:released");
    w.start(&id, "beta", false).unwrap();
    until("released", || w.m.stopped());
    w.b.kill();
    w.m.kill();
    w.m.boot();
    until("stuck", || w.moving(&id).is_some_and(|m| m.can_recover));
    assert_eq!(w.owners(&id), [""; 0], "nobody has it");
    assert!(!w.moving(&id).unwrap().can_cancel);
    w.recover(&id, "alpha").unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "alpha");
    assert_eq!(w.a.file(&id, "turns.txt").unwrap(), "work\n");
    w.a.send(&id, "again").unwrap();
    // The destination returns with what was prepared there, and drops it.
    w.b.boot();
    w.settled();
    w.at(&id, "alpha");
    w.clean(&id, "alpha");
}

/// Files that git ignores go along when a person says so, once for each machine.
#[test]
fn copied_files_are_offered_once() {
    let w = World::new();
    for n in [&w.a, &w.b] {
        std::fs::create_dir_all(n.repo.join(".recur")).unwrap();
        let toml = "copy_files = \".env*\"\n";
        std::fs::write(n.repo.join(".recur/project.toml"), toml).unwrap();
        std::fs::write(n.repo.join(".git/info/exclude"), ".recur/\n.env*\n").unwrap();
    }
    std::fs::write(w.a.repo.join(".env"), "SECRET=1\n").unwrap();
    let id = permanent(&w, "alpha", "files");
    w.start(&id, "beta", false).unwrap();
    until("there", || w.moving(&id).is_some_and(|m| m.over()));
    let m = w.moving(&id).unwrap();
    assert_eq!(
        (m.step, m.files.as_slice()),
        (MoveStep::Arrived, &[".env".to_owned()][..])
    );
    w.at(&id, "beta");
    assert!(!w.b.repo.join(".env").exists(), "nothing before a yes");
    let (s, id2) = (w.m.all(), id.clone());
    w.m.run(async move { s.manager.copy_missing_files(&id2).await.unwrap() });
    assert_eq!(
        std::fs::read_to_string(w.b.repo.join(".env")).unwrap(),
        "SECRET=1\n"
    );
    assert_eq!(w.b.file(&id, ".env").unwrap(), "SECRET=1\n");
    assert!(w.moving(&id).is_none());
    // Only what both copy, and nothing over what is there.
    let (s, p) = (w.b.local(), w.b.row(&id).unwrap().project_id);
    w.b.run(async move {
        for bad in [".env", "README.md", "../x", ".git/config", "other"] {
            assert!(
                s.projects.put_copied_file(&p, bad, "eA==").await.is_err(),
                "{bad}"
            );
        }
    });
    // Not asked again.
    let id = permanent(&w, "alpha", "files-two");
    std::fs::write(w.a.repo.join(".env.local"), "B=2\n").unwrap();
    w.start(&id, "beta", false).unwrap();
    assert_eq!(w.over(&id), None);
}

/// An app over the Manager: at no moment is the workspace gone from its list, nor there twice,
/// and it is told when to read it again.
#[test]
fn no_client_sees_it_gone() {
    let w = World::new();
    let id = permanent(&w, "alpha", "shown");
    w.a.send(&id, "hello").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = crate::router::Client::new();
    let (_fake, local) = crate::manager::machine(|_| {});
    let services = rt.block_on(async {
        let (router, services) = client.start(local);
        std::mem::forget(router);
        let target = w.m.target();
        services
            .machines
            .set_manager(&target, &w.m.code(), false)
            .await
            .unwrap();
        services
    });
    let list = |s: &recur_services::Services| {
        let s = s.clone();
        rt.block_on(async move { s.workspaces.list_workspaces().await.unwrap() })
    };
    until("listed", || list(&services).iter().any(|x| x.id == id));
    for to in ["beta", "manager", "alpha"] {
        let told = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (t, id2) = (told.clone(), id.clone());
        services.events().forward(move |ev| {
            if let recur_services::AppEvent::MachinesChanged(m) = ev
                && m.workspace_id == id2
            {
                t.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            true
        });
        let (s, id2) = (services.clone(), id.clone());
        let key = w.node(to).key.clone();
        rt.block_on(async move { s.manager.move_workspace(&id2, &key, false).await.unwrap() });
        let key = w.node(to).key.clone();
        let mut seen = false;
        until("it is there", || {
            let all = list(&services);
            let n = all.iter().filter(|x| x.id == id).count();
            assert_eq!(n, 1, "listed {n} times on the way to {to}");
            seen |= !services.machines.moves().is_empty();
            let there = services.machines.place(&id).as_ref() == Some(&key);
            there && services.machines.moves().is_empty()
        });
        assert!(seen, "its progress was shown");
        until("told", || told.load(std::sync::atomic::Ordering::SeqCst));
        // What is asked about it is answered by who has it.
        let (s, id2) = (services.clone(), id.clone());
        let items = rt.block_on(async move { s.workspaces.workspace_chat_items(&id2, "PA").await });
        assert!(!items.unwrap().is_empty());
    }
}

/// A parent takes its children along, each by itself.
#[test]
fn children_go_where_their_parent_goes() {
    let w = World::new();
    let parent = permanent(&w, "alpha", "parent");
    let child = permanent(&w, "alpha", "child");
    w.a.adopt(&child, &parent);
    until("known", || {
        let (s, child) = (w.m.all(), child.clone());
        w.m.run(async move {
            let all = s.workspaces.list_workspaces().await.unwrap();
            all.iter().any(|x| x.id == child && !x.parent_id.is_empty())
        })
    });
    w.start(&parent, "beta", false).unwrap();
    assert_eq!(w.over(&parent), None);
    assert_eq!(w.over(&child), None);
    w.at(&parent, "beta");
    w.at(&child, "beta");
    assert_eq!(w.b.row(&child).unwrap().parent_id, parent);
    // A child that goes alone leaves its parent.
    w.clean(&child, "beta");
    w.start(&child, "alpha", false).unwrap();
    assert_eq!(w.over(&child), None);
    w.at(&child, "alpha");
    w.at(&parent, "beta");
}

/// A journal that was preparing days ago (a backup, a Manager that was off) asks nobody to move
/// now. One whose machine may have let go is finished, however old.
#[test]
fn an_old_move_that_had_not_begun_is_off() {
    let mut w = World::new();
    for (point, at) in [("move:carried", "alpha"), ("move:release", "beta")] {
        let id = permanent(&w, "alpha", "old");
        w.a.send(&id, "work").unwrap();
        w.m.stop_at(point);
        w.start(&id, "beta", false).unwrap();
        until(point, || w.m.stopped());
        w.m.kill();
        let file = w.m.dir.join(format!("data/moves/{id}.json"));
        let mut j: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        j["began"] = (j["began"].as_i64().unwrap_or(0) - 2 * 86_400_000).into();
        std::fs::write(&file, j.to_string()).unwrap();
        w.m.boot();
        w.settled();
        let over = w.over(&id);
        w.at(&id, at);
        w.clean(&id, at);
        match at {
            "alpha" => {
                assert!(over.is_some_and(|e| e.contains("hasn't moved")));
                w.cancel(&id).unwrap();
                w.start(&id, "beta", false).unwrap();
                assert_eq!(w.over(&id), None, "again, as any");
            }
            _ => assert_eq!(over, None),
        }
    }
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (from, to) = (e.path(), to.join(e.file_name()));
        match from.is_dir() {
            true => copy_dir(&from, &to),
            false => drop(std::fs::copy(from, to).unwrap()),
        }
    }
}

/// The Manager's disk goes back to before a move. What a person recovers then is later than what
/// any machine says it has, so the workspace has one owner again.
#[test]
fn a_manager_from_a_backup_makes_no_second_owner() {
    const FILES: &[&str] = &["placement.json", "saving.json"];
    const DIRS: &[&str] = &["saves", "moves", "machines"];
    let mut w = World::new();
    let id = permanent(&w, "alpha", "backup");
    w.a.send(&id, "then").unwrap();
    saved(&w, &id);
    let (data, kept) = (w.m.dir.join("data"), w.m.dir.join("kept"));
    for f in FILES {
        on_disk(&w, f, &id);
    }
    // Of one moment, and not while its files change.
    w.m.kill();
    for d in DIRS {
        std::fs::create_dir_all(data.join(d)).unwrap();
        copy_dir(&data.join(d), &kept.join(d));
    }
    for f in FILES {
        std::fs::copy(data.join(f), kept.join(f)).unwrap();
    }
    w.m.boot();
    w.settled();
    w.start(&id, "beta", false).unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "beta");
    w.clean(&id, "beta");
    w.b.send(&id, "since").unwrap();

    w.m.kill();
    w.a.kill();
    for d in DIRS {
        copy_dir(&kept.join(d), &data.join(d));
    }
    for f in FILES {
        std::fs::copy(kept.join(f), data.join(f)).unwrap();
    }
    w.m.boot();
    let s = w.m.all();
    until("beta says it has it", || {
        let s = s.clone();
        let all =
            w.m.run(async move { s.manager.list_conflicts().await.unwrap() });
        all.iter().any(|c| c.workspace_id == id)
    });
    let no = w.recover(&id, "manager").unwrap_err().message;
    assert!(no.contains("beta") && no.contains("first"), "{no}");
    // A person says that what is on record is it: the claim is in nobody's way then.
    let (m, id2, key) = (s.clone(), id.clone(), w.a.key.clone());
    w.m.run(async move { m.manager.resolve_conflict(&id2, &key).await.unwrap() });
    let m = s.clone();
    let left =
        w.m.run(async move { m.manager.list_conflicts().await.unwrap() });
    assert!(left.is_empty(), "{left:?}");
    // And after a restart.
    w.m.kill();
    w.m.boot();
    let s = w.m.all();
    until("beta is back", || {
        let list = s.machines.list();
        list.iter().any(|m| m.key == w.b.key && m.connected())
    });
    w.recover(&id, "manager").unwrap();
    assert_eq!(w.over(&id), None);
    until("one owner", || w.owners(&id) == ["manager"]);
    // What beta has more is a copy for a person to decide about.
    until("a copy", || s.machines.copies(&id).iter().any(|c| c.lost));
    assert_eq!(w.b.file(&id, "turns.txt").unwrap(), "then\nsince\n");
}

/// Where it went is on disk with its row: a Manager that starts without that machine lists it.
#[test]
fn a_manager_that_starts_without_its_machine_lists_what_went_there() {
    let mut w = World::new();
    let id = permanent(&w, "manager", "goes");
    w.start(&id, "beta", false).unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "beta");
    w.clean(&id, "beta");
    on_disk(&w, &format!("machines/{}.json", w.b.key), &id);
    on_disk(&w, "placement.json", &id);
    w.b.kill();
    w.m.kill();
    w.m.boot();
    let key = w.b.key.clone();
    let s = w.m.all();
    assert_eq!(s.machines.place(&id), Some(key));
    let all =
        w.m.run(async move { s.workspaces.list_workspaces().await.unwrap() });
    assert_eq!(all.iter().filter(|x| x.id == id).count(), 1);
}
