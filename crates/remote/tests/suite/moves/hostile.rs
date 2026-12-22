//! A compromised machine lies to the Manager that moves workspaces.

use recur_engine::bus::{EngineEvent, WorkspaceUpdated};
use recur_store::Owner;

use super::world::{World, until};
use super::{away, permanent, saved};

/// The source's receipt is for what was asked of it, whatever it says.
#[test]
fn a_release_names_nothing_but_what_was_asked() {
    let w = World::new();
    let victim = permanent(&w, "manager", "victim");
    let id = permanent(&w, "alpha", "bait");
    w.m.send(&victim, "mine").unwrap();
    // The victim's own move stands still where it is prepared and not released.
    w.m.stop_at("move:final");
    w.start(&victim, "beta", false).unwrap();
    until("prepared", || w.m.stopped());
    let s = w.b.local();
    let import =
        w.b.run(async move { s.saves.list_imports().await.unwrap().remove(0) });
    let (to, v) = (w.b.key.clone(), victim.clone());
    w.a.lies.lock().release = Some(Box::new(move |r| {
        r.map(|mut r| {
            r.workspace_id.clone_from(&v);
            r.digest.clone_from(&import.digest);
            r.to.machine.clone_from(&to);
            r.generation = 7;
            r.recovered = true;
            r
        })
    }));
    w.start(&id, "beta", false).unwrap();
    // Its own workspace is what its lie is about.
    until("asked twice", || {
        w.moving(&id).is_none_or(|m| m.can_recover)
    });
    assert_eq!(w.owners(&victim), ["manager"], "one owner of the other");
    w.recover(&id, "manager").unwrap();
    assert_eq!(w.over(&id), None);
    w.at(&id, "manager");
    assert_eq!(w.m.row(&id).unwrap().generation, 2);
}

/// A machine may say any generation of its own workspace. A person goes on elsewhere all the same.
#[test]
fn no_generation_keeps_a_workspace_from_being_recovered() {
    for far in [i64::MAX, i64::MAX - 1, recur_domain::MAX_GENERATION] {
        let mut w = World::new();
        let id = permanent(&w, "alpha", "far");
        w.a.send(&id, "kept").unwrap();
        saved(&w, &id);
        let owner = Owner {
            generation: far,
            ..Owner::default()
        };
        w.a.store().set_owner(&id, owner).unwrap();
        w.a.send(&id, "more").unwrap();
        // A write to the store alone is no event.
        let changed = WorkspaceUpdated {
            workspace_id: id.clone(),
            ..WorkspaceUpdated::default()
        };
        let bus = &w.a.engine().bus;
        bus.publish(EngineEvent::WorkspaceUpdated(changed));
        let s = w.m.all();
        until("listed so", || {
            let (s, id) = (s.clone(), id.clone());
            let all =
                w.m.run(async move { s.workspaces.list_workspaces().await.unwrap() });
            all.iter().any(|x| x.id == id && x.generation == far)
        });
        w.a.kill();
        away(&w, "alpha");
        w.recover(&id, "beta").unwrap();
        assert_eq!(w.over(&id), None, "{far}");
        until("there", || w.b.works(&id));
        w.b.send(&id, "goes on").unwrap();
        saved(&w, &id);
        w.start(&id, "manager", false).unwrap();
        assert_eq!(w.over(&id), None, "and on, {far}");
        w.at(&id, "manager");
    }
}

/// What a destination says it lacks is of the save that is sent to it.
#[test]
fn a_destination_gets_no_part_of_another_save() {
    let w = World::new();
    let secret = permanent(&w, "manager", "secret");
    w.m.send(&secret, "private").unwrap();
    let s = w.m.all();
    w.m.run(async move { s.manager.set_saving("", true).await.unwrap() });
    saved(&w, &secret);
    let up = w.m.saved(&secret);
    let part = up.manifest.parts[0].clone();
    let id = permanent(&w, "alpha", "bait");
    let asked = part.clone();
    w.b.lies.lock().begin = Some(Box::new(move |mut i| {
        i.missing.push(recur_domain::SavePartLeft {
            sha256: asked.sha256.clone(),
            size: asked.size,
            received: 0,
        });
        i
    }));
    w.start(&id, "beta", false).unwrap();
    w.over(&id);
    let sent = w.b.lies.lock().sent.clone();
    assert!(sent.iter().all(|(sha, _)| *sha != part.sha256));
}

/// The files a person is asked about are of the project the workspace is of.
#[test]
fn a_destination_is_offered_no_files_of_another_project() {
    let w = World::new();
    for n in [&w.a, &w.b] {
        let other = n.dir.join("other");
        std::fs::create_dir_all(other.join(".recur")).unwrap();
        super::git(&other, &["init", "-q", "-b", "main"]);
        std::fs::write(other.join("README.md"), "other\n").unwrap();
        super::git(&other, &["add", "README.md"]);
        super::git(&other, &["commit", "-qm", "one"]);
        super::git(
            &other,
            &["remote", "add", "origin", "https://github.com/acme/other"],
        );
        std::fs::write(
            other.join(".recur/project.toml"),
            "copy_files = \".env*\"\n",
        )
        .unwrap();
        std::fs::write(other.join(".git/info/exclude"), ".recur/\n.env*\n").unwrap();
        let (s, path) = (n.local(), other.to_string_lossy().into_owned());
        n.run(async move {
            let p = recur_domain::Project {
                name: "other".into(),
                repo_path: path,
                base_branch: "main".into(),
                ..Default::default()
            };
            s.projects.add_project(&p).await.unwrap();
        });
    }
    std::fs::write(w.a.dir.join("other/.env"), "SECRET=1\n").unwrap();
    let s = w.m.all();
    until("joined", || {
        let s2 = s.clone();
        let all =
            w.m.run(async move { s2.projects.list_projects().await.unwrap() });
        let other = all.iter().find(|p| p.name == "other");
        other.is_some_and(|p| s.machines.project_places(&p.id).len() == 2)
    });
    let id = permanent(&w, "alpha", "bait");
    let (store, s) = (w.b.store(), w.b.local());
    let all =
        w.b.run(async move { s.projects.list_projects().await.unwrap() });
    let other = all.iter().find(|p| p.name == "other").unwrap().id.clone();
    let moved = id.clone();
    w.b.lies.lock().activated = Some(Box::new(move |r| {
        store.update_workspace(&moved, |w| w.project_id.clone_from(&other));
        r
    }));
    w.start(&id, "beta", false).unwrap();
    assert_eq!(w.over(&id), None, "nothing is offered");
}

/// A machine that never answers does not keep the others from being saved.
#[test]
fn machines_that_hold_up_their_saves_hold_up_no_others() {
    let w = World::new();
    let router = w.m.router();
    router.set_pull_limit(std::time::Duration::from_secs(2));
    let held = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
    for n in [&w.a, &w.b] {
        let held = std::sync::Arc::clone(&held);
        n.lies.lock().take = Some(Box::new(move |m| {
            while !held.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            m
        }));
        let id = permanent(&w, n.name, "held");
        n.send(&id, "work").unwrap();
    }
    std::thread::sleep(std::time::Duration::from_secs(4));
    let s = w.m.all();
    w.m.run(async move { s.manager.set_saving("", true).await.unwrap() });
    let id = permanent(&w, "manager", "mine");
    w.m.send(&id, "work").unwrap();
    saved(&w, &id);
    held.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// What is kept of a save beside its parts is read again with every look at the store.
#[test]
fn a_manifest_is_no_place_to_keep_anything() {
    let w = World::new();
    let id = permanent(&w, "alpha", "long");
    w.a.lies.lock().take = Some(Box::new(|mut m| {
        m.title = "x".repeat(40 << 20);
        m
    }));
    w.a.send(&id, "work").unwrap();
    let s = w.m.all();
    until("refused", || {
        let (s, id) = (s.clone(), id.clone());
        let said =
            w.m.run(async move { s.manager.save_status(&id).await.unwrap() });
        assert_eq!(said.saved_at, 0);
        said.why.contains("too large")
    });
    let kept = std::fs::metadata(w.m.dir.join("data/saving.json"));
    assert!(kept.map_or(0, |m| m.len()) < 1 << 20);
}

/// One machine does not fill the disk that the others' saves are on.
#[test]
fn a_machine_keeps_at_most_half_of_what_may_be_kept() {
    let w = World::new();
    w.m.router().set_free_space((2 << 30) + (3 << 20));
    let id = permanent(&w, "alpha", "large");
    let dir = w.a.dir.join("data/workspaces").join(&id).join("artifacts");
    std::fs::create_dir_all(&dir).unwrap();
    let bytes: Vec<u8> = (0..2u32 << 20)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(dir.join("large.bin"), bytes).unwrap();
    w.a.send(&id, "work").unwrap();
    let s = w.m.all();
    until("refused", || {
        let (s, id) = (s.clone(), id.clone());
        let said =
            w.m.run(async move { s.manager.save_status(&id).await.unwrap() });
        assert_eq!(said.saved_at, 0);
        said.why.contains("half")
    });
    let other = permanent(&w, "beta", "small");
    w.b.send(&other, "work").unwrap();
    saved(&w, &other);
}
