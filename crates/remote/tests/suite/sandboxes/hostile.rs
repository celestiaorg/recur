//! A sandbox that was taken over, or whose provider and Manager fail at the wrong moment: what it
//! costs, what it loses and whom it reaches.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use recur_domain::{Pr, Project, WorkspaceStart};
use recur_runners::driver::{Error, State};
use recur_services::api::{SandboxAction, SandboxProvider, SandboxState};

use super::trust::{asleep, edit, record, recover};
use super::{World, until};
use crate::moves::liar::Marks;
use crate::moves::world::{git, until_seen};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

fn pause(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs));
}

fn read(w: &World, id: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(record(w, id)).unwrap()).unwrap()
}

/// A start that its box got and the Manager has not written down, with what happens before it is
/// back.
fn begun(w: &mut World, text: &'static str, f: impl FnOnce(&World)) -> String {
    w.m.stop_at("sbx:begun");
    w.start_with(|s| s.start.text = text.into()).unwrap();
    until("begun", || w.m.stopped());
    f(w);
    w.reboot();
    let all = w.m.all().machines.sandboxes().boxes;
    all[0].workspace_id.clone()
}

#[test]
fn a_start_that_fails_after_its_message_arrived_keeps_its_box() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = begun(&mut w, "begun", |w| {
        w.did("begun");
        for op in ["check", "wake"] {
            let refused = Error::Auth("expired".into());
            w.cloud.faults.lock().push_back((op, refused));
        }
    });
    w.is(&id, SandboxState::Failed);
    pause(1);
    assert_eq!(w.cloud.names().len(), 1);
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("begun"));
    w.act(&id, SandboxAction::Retry).unwrap();
    w.safe(&id);
    assert_eq!(w.times("begun"), 1);
    assert_eq!(w.cloud.names().len(), 1);
}

#[test]
fn a_workspace_that_moved_in_is_not_thrown_away_by_calling_its_start_off() {
    let mut w = World::with(|p| p.idle_min = 120);
    let mine = w.m.workspace("mine");
    w.m.send(&mine.id, "said here").unwrap();
    let id = mine.id.clone();
    w.crash_at("sbx:delivered", |w| {
        w.start_with(|s| {
            s.workspace_id = id.clone();
            s.start = WorkspaceStart::default();
        })
        .unwrap();
    });
    for phase in ["failed", "starting"] {
        edit(&mut w, &id, |r| {
            r["phase"] = phase.into();
            r["delivered"] = false.into();
        });
        let _ = w.act(&id, SandboxAction::Cancel);
        pause(2);
        assert_eq!(w.cloud.names().len(), 1, "{phase}");
    }
    w.safe(&id);
    w.cloud.with(|n| assert!(n.owns(&id)));
}

/// A step that fails leaves no box, whatever it got to.
#[test]
fn a_first_start_that_fails_half_way_leaves_nothing_that_runs() {
    let w = World::new();
    for op in ["put", "network"] {
        let e = Error::Rejected("no such thing".into());
        w.cloud.faults.lock().push_back((op, e));
        let id = w.start_with(|_| {}).unwrap();
        w.is(&id, SandboxState::Failed);
        until("no box", || w.cloud.names().is_empty());
        until("not counted", || {
            w.sandbox(&id).is_some_and(|b| b.since == 0)
        });
        w.act(&id, SandboxAction::Cancel).unwrap();
        until("gone", || w.sandbox(&id).is_none());
    }
}

/// What an untrusted box says it lacks opens no network.
#[test]
fn a_box_does_not_have_its_network_opened_by_what_it_says() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = begun(&mut w, "begun", |w| {
        for b in w.cloud.boxes.lock().values_mut() {
            b.says_new = true;
        }
    });
    until("over", || {
        w.sandbox(&id)
            .is_some_and(|b| b.safe || b.state == SandboxState::Failed)
    });
    let boxes = w.cloud.boxes.lock();
    let exposed: Vec<bool> = boxes.values().map(|b| b.exposed).collect();
    assert_eq!(exposed, [false]);
}

/// Its host never answers: it is not woken for ever, or longer than somebody waits.
#[test]
fn a_box_that_does_not_answer_is_put_to_sleep() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    w.cloud.silent.store(true, Ordering::Relaxed);
    let now = super::now();
    edit(&mut w, &id, |r| {
        r["phase"] = "waking".into();
        (r["since"], r["counted"]) = ((now - HOUR).into(), (now - HOUR).into());
        (r["cap"], r["ends"]) = ((now + HOUR).into(), (now + HOUR).into());
        r["began"] = now.into();
    });
    until("asleep", || {
        w.sandbox(&id)
            .is_some_and(|b| b.since == 0 && b.why.contains("in time"))
    });
    assert!(w.cloud.running().is_empty());
    let wakes = w.cloud.count("wake");
    pause(3);
    assert_eq!(w.cloud.count("wake"), wakes);
}

/// What cannot be saved is fetched once, and not again and again.
#[test]
fn a_box_whose_state_is_never_saved_is_woken_for_it_once() {
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.lies.lock().marks = Marks::Nothing;
    let wakes = w.cloud.count("wake");
    until("asleep", || w.act(&id, SandboxAction::Sleep).is_ok());
    until("looked at", || w.cloud.count("wake") > wakes);
    pause(12);
    assert_eq!(w.cloud.count("wake"), wakes + 1);
    assert!(w.sandbox(&id).unwrap().unsaved && w.cloud.names().len() == 1);
}

/// A call that is never answered keeps no person from ending it.
#[test]
fn a_box_that_hangs_can_be_thrown_away() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.lies.lock().marks = Marks::Hangs;
    pause(2);
    until("asked", || w.act(&id, SandboxAction::Delete).is_ok());
    pause(1);
    w.act(&id, SandboxAction::Discard).unwrap();
    until("gone", || w.cloud.names().is_empty());
}

/// What its deletion waits for is let go of, and it is woken for that once.
#[test]
fn a_deletion_that_waits_can_be_made_to_let_go() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let wakes = w.cloud.count("wake");
    // It was woken for its newest state and did not answer.
    edit(&mut w, &id, |r| {
        r["phase"] = "deleting".into();
        r["unsaved"] = true.into();
        (r["collecting"], r["collected"]) = (true.into(), true.into());
    });
    until("kept", || {
        w.sandbox(&id)
            .is_some_and(|b| b.why.contains("Not deleted"))
    });
    assert_eq!(w.cloud.count("wake"), wakes);
    w.cloud.down.store(true, Ordering::Relaxed);
    w.act(&id, SandboxAction::Delete).unwrap();
    w.act(&id, SandboxAction::Discard).unwrap();
    assert_eq!(read(&w, &id)["discard"], true);
    w.cloud.down.store(false, Ordering::Relaxed);
    until("gone", || w.cloud.names().is_empty());
    assert_eq!(w.cloud.count("wake"), wakes);
}

/// With the laptop closed it ran until its end and not until somebody looked.
#[test]
fn what_stopped_by_itself_counts_until_it_did() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
    let (now, name) = (super::now(), w.cloud.names()[0].clone());
    let before = w.settings().used;
    w.m.kill();
    w.cloud.stop(&name);
    edit(&mut w, &id, |r| {
        (r["since"], r["counted"]) = ((now - 3 * DAY).into(), (now - 3 * DAY).into());
        r["ends"] = (now - 3 * DAY + HOUR).into();
    });
    until("stopped", || {
        w.sandbox(&id).is_some_and(|b| b.ran > 0 && b.since == 0)
    });
    let ran = w.sandbox(&id).unwrap().ran;
    assert!((HOUR..HOUR + HOUR / 10).contains(&ran), "{ran}");
    let used = w.settings().used - before;
    assert!(used < HOUR + HOUR / 10, "{used}");
}

/// A start that failed counts as running only while it does.
#[test]
fn a_failed_start_is_not_counted_for_ever() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = begun(&mut w, "begun", |_| {});
    w.safe(&id);
    let (now, name) = (super::now(), w.cloud.names()[0].clone());
    w.m.kill();
    w.cloud.stop(&name);
    edit(&mut w, &id, |r| {
        r["phase"] = "starting".into();
        r["delivered"] = false.into();
        r["began"] = (now - DAY - HOUR).into();
        (r["since"], r["counted"]) = ((now - DAY).into(), (now - DAY).into());
        r["ends"] = (now - DAY + HOUR).into();
    });
    w.is(&id, SandboxState::Failed);
    until("not counted", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    let used = w.settings().used;
    assert!(used < 2 * HOUR, "{used}");
    w.limits(1, 0);
    w.start("another");
}

/// One whose workspace went on elsewhere takes nothing of another's back.
#[test]
fn a_box_made_again_has_only_what_is_still_its_own() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let child = w.cloud.with(|n| {
        let project = n.store().workspace(&id).unwrap().project_id;
        n.workspace_of(&project, "child").id
    });
    w.cloud.with(|n| n.send(&child, "child work").unwrap());
    until("both", || {
        read(&w, &id)["workspaces"].as_array().unwrap().len() == 2
    });
    w.act(&id, SandboxAction::Sleep).unwrap();
    asleep(&w, &id);
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    recover(&w, &child).unwrap();
    until("here", || w.m.owns(&child));
    w.m.send(&child, "more here").unwrap();
    w.send(&id, "again").unwrap();
    assert!(w.m.owns(&child) && w.m.works(&child));
    w.cloud.with(|n| assert!(!n.owns(&child)));
    assert!(w.m.all().machines.place(&child).is_none());
}

/// Its row goes, and not the saves of what went on elsewhere.
#[test]
fn a_box_that_is_removed_takes_no_saves_of_anothers() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let child = w.cloud.with(|n| {
        let project = n.store().workspace(&id).unwrap().project_id;
        n.workspace_of(&project, "child").id
    });
    until("both", || {
        read(&w, &id)["workspaces"].as_array().unwrap().len() == 2
    });
    w.act(&id, SandboxAction::Sleep).unwrap();
    asleep(&w, &id);
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    recover(&w, &child).unwrap();
    until("here", || w.m.owns(&child));
    w.act(&id, SandboxAction::Remove).unwrap();
    until("no row", || w.sandbox(&id).is_none());
    // It is marked so until the recovery that just ended is on record.
    until("kept", || {
        let kept = w.call(|s| async move { s.manager.saves_overview().await.unwrap() });
        let gone = |id: &str| {
            let k = kept.workspaces.iter().find(|k| k.workspace_id == id);
            k.map(|k| k.gone)
        };
        (gone(&id), gone(&child)) == (Some(true), Some(false))
    });
}

/// What its project's remote is, is not for a box to say: another project's code would be sent
/// into it when it is made again.
#[test]
fn a_box_is_not_given_another_projects_code() {
    let w = World::with(|p| p.idle_min = 120);
    // Another project here, which is nobody else's business.
    let repo = w.m.dir.join("private");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("secret.txt"), "secret").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "secret"]);
    let url = "https://localhost:9/acme/private";
    git(&repo, &["remote", "add", "origin", url]);
    let path = repo.to_string_lossy().into_owned();
    w.call(move |s| async move {
        let p = Project {
            name: "private".into(),
            repo_path: path,
            base_branch: "main".into(),
            ..Project::default()
        };
        s.projects.add_project(&p).await.unwrap()
    });
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    // Its machine says, after its lists were read and before its first save, whose code it has.
    w.cloud.with(|n| {
        let project = n.store().workspace(&id).unwrap().project_id;
        let repo = n.store().project(&project).unwrap().repo_path;
        git(
            std::path::Path::new(&repo),
            &["remote", "set-url", "origin", url],
        );
    });
    *w.cloud.pace.lock() = Duration::ZERO;
    until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
    let mut kept = String::new();
    until("on disk", || {
        kept = std::fs::read_to_string(w.m.dir.join("data/saving.json")).unwrap_or_default();
        kept.contains(&id)
    });
    assert!(!kept.contains("acme/private"), "{kept}");
    w.act(&id, SandboxAction::Sleep).unwrap();
    asleep(&w, &id);
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    w.send(&id, "again").unwrap();
    w.cloud.with(|n| {
        let s = n.local();
        let all = n.run(async move { s.projects.list_projects().await.unwrap() });
        assert!(
            all.iter().all(|p| !p.join_key.contains("private")),
            "{all:?}"
        );
    });
}

/// An agent that forks makes the fork its remote.
#[test]
fn a_box_whose_remote_became_a_fork_is_of_its_project() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.with(|n| {
        let project = n.store().workspace(&id).unwrap().project_id;
        let repo = n.store().project(&project).unwrap().repo_path;
        let fork = "https://localhost:9/someone/fork";
        git(
            std::path::Path::new(&repo),
            &["remote", "set-url", "origin", fork],
        );
    });
    w.send(&id, "more").unwrap();
    std::thread::sleep(Duration::from_secs(5));
    let of = w.call(|s| async move { s.workspaces.list_workspaces().await.unwrap() });
    let of = of.into_iter().find(|x| x.id == id).unwrap().project_id;
    let all = w.call(|s| async move { s.projects.list_projects().await.unwrap() });
    assert!(all.iter().any(|p| p.id == of), "{of}: {all:?}");
}

/// Of two boxes that both say a request is of their branch, neither gets its calls.
#[test]
fn a_request_two_boxes_claim_is_neithers() {
    let w = World::with(|p| p.idle_min = 120);
    let (one, two) = (w.start("one"), w.start("two"));
    for id in [&one, &two] {
        w.safe(id);
    }
    w.did("one");
    w.did("two");
    let here = w.project();
    let pr = |project: &str, of: &str, branch: &str| Pr {
        id: format!("gh-{project}-7"),
        number: 7,
        project_id: project.to_owned(),
        workspace_id: of.to_owned(),
        title: "a request".into(),
        branch: branch.into(),
        author_login: "sam".into(),
        viewer_login: "sam".into(),
        ..Pr::default()
    };
    w.m.store().add_pr(pr(&here, "", "feature")).unwrap();
    let list = || w.call(|s| async move { s.prs.list_prs().await.unwrap() });
    let says = |id: &str| {
        let boxes = w.cloud.boxes.lock();
        let mut nodes = boxes.values().filter_map(|b| b.node.as_ref());
        let n = nodes.find(|n| n.owns(id)).expect("its box");
        let project = n.store().workspace(id).unwrap().project_id;
        n.store()
            .update_workspace(id, |w| w.branch = "feature".into());
        n.store().add_pr(pr(&project, id, "feature")).unwrap();
    };
    says(&one);
    w.read_again(&one);
    until("its own", || list().iter().any(|p| p.workspace_id == one));
    says(&two);
    w.read_again(&two);
    until("neither's", || {
        list().iter().all(|p| p.workspace_id.is_empty())
    });
}

/// What a box says of itself goes to every client each time something changes.
#[test]
fn a_box_that_says_too_much_is_cut_short() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.with(|n| {
        n.store().update_workspace(&id, |w| {
            w.short = "x".repeat(6 << 20);
            w.goal = "y".repeat(6 << 20);
        });
        let (eng, id) = (n.engine(), id.clone());
        n.run(async move {
            eng.ask_user(
                &id,
                "PA",
                recur_agent_tools::AskUserRequest {
                    question: "z".repeat(6 << 20),
                    ..Default::default()
                },
            )
        });
    });
    w.read_again(&id);
    w.is(&id, SandboxState::NeedsYou);
    until("asleep", || w.act(&id, SandboxAction::Sleep).is_ok());
    until("asleep", || w.sandbox(&id).is_some_and(|b| b.since == 0));
    let said = serde_json::to_vec(&w.m.all().machines.sandboxes())
        .unwrap()
        .len();
    assert!(said < 1 << 20, "{said}");
}

#[test]
fn a_total_that_a_box_says_takes_nothing_from_the_others() {
    use recur_services::AppEvent;
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    for n in [i64::MIN, i64::MAX] {
        let counts = recur_domain::AttentionCounts {
            unseen: n,
            dock: n,
            inbox_unread: n,
            ..Default::default()
        };
        w.cloud.with(|node| {
            let ev = recur_services::events::AttentionUpdated {
                counts: counts.clone(),
                ..Default::default()
            };
            node.local()
                .events()
                .publish(AppEvent::AttentionUpdated(ev));
        });
        pause(1);
        let all = w.call(|s| async move { s.workspaces.attention_counts().await.unwrap() });
        assert!((0..100_000).contains(&all.dock), "{all:?}");
        assert!((0..100_000).contains(&all.unseen), "{all:?}");
    }
}

#[test]
fn preparing_counts_among_what_runs_at_once() {
    let w = World::new();
    w.limits(1, 0);
    let other = w
        .call(move |s| async move {
            let p = recur_services::api::SandboxProvider {
                name: "Other".into(),
                ..Default::default()
            };
            s.manager.save_sandbox_provider(&p, "").await
        })
        .unwrap();
    let project = w.project();
    let prepare = |provider: &str| {
        let (provider, project) = (provider.to_owned(), project.clone());
        w.call(move |s| async move { s.manager.prepare_sandbox(&provider, &project).await })
    };
    w.cloud.slow.store(true, Ordering::Relaxed);
    prepare(&w.provider).unwrap();
    let no = prepare(&other).unwrap_err().message;
    assert!(no.contains("limit"), "{no}");
    let no = w.start_with(|_| {}).unwrap_err().message;
    assert!(no.contains("limit"), "{no}");
    w.cloud.slow.store(false, Ordering::Relaxed);
    until("prepared", || {
        w.settings()
            .prepared
            .iter()
            .any(|p| p.at > 0 && p.now.is_empty())
    });
    prepare(&other).unwrap();
    until("both", || w.cloud.snapshots.lock().len() == 2);
}

/// What was prepared costs at its provider, and nothing else knows of it.
#[test]
fn what_was_prepared_is_not_left_behind() {
    let w = World::new();
    let (provider, project) = (w.provider.clone(), w.project());
    let prepare = || {
        let (p, j) = (provider.clone(), project.clone());
        w.call(move |s| async move { s.manager.prepare_sandbox(&p, &j).await })
            .unwrap();
        until("prepared", || {
            let set = w.settings();
            set.prepared.iter().any(|p| p.at > 0 && p.now.is_empty())
        });
    };
    prepare();
    let drop = || {
        let (p, j) = (provider.clone(), project.clone());
        w.call(move |s| async move { s.manager.delete_prepared_sandbox(&p, &j).await })
    };
    let refused = Error::Auth("expired".into());
    w.cloud.faults.lock().push_back(("unsnap", refused));
    assert!(drop().unwrap_err().message.contains("rejected the key"));
    assert_eq!(w.settings().prepared.len(), 1);
    drop().unwrap();
    assert!(w.cloud.snapshots.lock().is_empty() && w.settings().prepared.is_empty());
    // Of another image it is none of this provider's.
    prepare();
    let mut p = w.settings().providers.remove(0);
    p.image = "ubuntu:24.04".into();
    w.call(move |s| async move { s.manager.save_sandbox_provider(&p, "").await })
        .unwrap();
    assert!(w.cloud.snapshots.lock().is_empty() && w.settings().prepared.is_empty());
}

/// Its boxes would be looked for where they never were, and the real ones run unseen.
#[test]
fn a_provider_with_sandboxes_is_not_made_another() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    let save = |f: &dyn Fn(&mut SandboxProvider)| {
        let mut p = w.settings().providers.remove(0);
        f(&mut p);
        w.call(move |s| async move { s.manager.save_sandbox_provider(&p, "").await })
    };
    assert!(save(&|p| p.project = "prj_other".into()).is_err());
    assert!(save(&|p| p.context = "other".into()).is_err());
    assert!(save(&|p| p.ssh = "me@other".into()).is_err());
    save(&|p| p.name = "Renamed".into()).unwrap();
    w.act(&id, SandboxAction::Discard).unwrap();
    until("deleted", || w.cloud.names().is_empty());
    // Nor removed while something is left over there.
    let _ = w.act(&id, SandboxAction::Remove);
    until("gone", || w.sandbox(&id).is_none());
    w.cloud.add("s-left", None);
    until("left over", || !w.settings().orphans.is_empty());
    let delete = || {
        let id = w.provider.clone();
        w.call(move |s| async move { s.manager.delete_sandbox_provider(&id).await })
    };
    assert!(
        delete()
            .unwrap_err()
            .message
            .contains("untracked sandboxes")
    );
    let (p, name) = (w.provider.clone(), "s-left".to_owned());
    w.call(move |s| async move { s.manager.delete_sandbox_orphan(&p, &name).await })
        .unwrap();
    delete().unwrap();
}

/// What is deleted while its provider says what there is, is in the answer and not left over.
#[test]
fn what_was_deleted_meanwhile_is_not_left_over() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.cloud.add("s-left", None);
    until("left over", || !w.settings().orphans.is_empty());
    let held = Arc::new(tokio::sync::Semaphore::new(0));
    *w.cloud.lists.lock() = Some(Arc::clone(&held));
    until("asked", || w.cloud.count("held") == 1);
    let p = w.provider.clone();
    w.call(move |s| async move { s.manager.delete_sandbox_orphan(&p, "s-left").await })
        .unwrap();
    w.act(&id, SandboxAction::Discard).unwrap();
    until("deleted", || w.cloud.names().is_empty());
    until("shown", || w.sandbox(&id).is_none_or(|b| b.deleted));
    held.add_permits(1);
    until("asked again", || w.cloud.count("held") == 2);
    let left = w.settings().orphans;
    assert!(left.is_empty(), "{left:?}");
    held.add_permits(1000);
}

/// One that runs and should not is put to sleep, whoever started it.
#[test]
fn a_sleeping_box_that_runs_is_put_to_sleep_again() {
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let name = w.cloud.names()[0].clone();
    w.cloud.boxes.lock().get_mut(&name).unwrap().state = State::Running;
    until("asleep", || w.cloud.running().is_empty());
    assert_eq!(w.state(&id), Some(SandboxState::Finished));
}

/// It was seen to be saved, ran on unseen, and its workspace went on without it.
#[test]
fn what_a_box_did_unseen_is_not_deleted_with_it() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
    w.cloud.link(false);
    w.cloud.down.store(true, Ordering::Relaxed);
    let now = super::now();
    edit(&mut w, &id, |r| {
        assert_eq!(r["unsaved"], false);
        r["ends"] = (now - 1).into();
    });
    recover(&w, &id).unwrap();
    until("here", || w.m.owns(&id) && w.sandbox(&id).is_none());
    w.cloud.down.store(false, Ordering::Relaxed);
    w.reboot();
    until("left over", || !w.settings().orphans.is_empty());
    assert_eq!(w.cloud.names().len(), 1);
}

#[test]
fn a_provider_with_a_project_that_starts_ready_is_not_removed() {
    let w = World::new();
    let (provider, project) = (w.provider.clone(), w.project());
    let (p, j) = (provider.clone(), project.clone());
    w.call(move |s| async move { s.manager.prepare_sandbox(&p, &j).await })
        .unwrap();
    until("prepared", || {
        let set = w.settings();
        set.prepared.iter().any(|p| p.at > 0 && p.now.is_empty())
    });
    let gone = provider.clone();
    let no = w.call(move |s| async move { s.manager.delete_sandbox_provider(&gone).await });
    assert!(no.unwrap_err().message.contains("Start ready"));
    let (p, j) = (provider.clone(), project);
    w.call(move |s| async move { s.manager.delete_prepared_sandbox(&p, &j).await })
        .unwrap();
    w.call(move |s| async move { s.manager.delete_sandbox_provider(&provider).await })
        .unwrap();
    assert!(w.cloud.snapshots.lock().is_empty());
}

/// What is due in a box is its own word: by itself it runs for its longest run a day, whatever it
/// says, and then waits for a person.
#[test]
fn a_box_wakes_itself_for_its_longest_run_a_day() {
    const CAP: i64 = 600_000;
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    let wakes = w.cloud.count("wake");
    let due = |w: &mut World, from: i64, ran: i64| {
        let now = super::now();
        edit(w, &id, |r| {
            r["nextDue"] = (now - 1).into();
            (r["autoFrom"], r["autoRan"]) = ((now - from).into(), ran.into());
        });
    };
    due(&mut w, HOUR, CAP);
    until("it says so", || {
        let b = w.sandbox(&id).unwrap();
        b.line(super::now()).contains("Waiting for you")
    });
    pause(2);
    assert_eq!(w.cloud.count("wake"), wakes);
    // What is left of it is how long it may run.
    due(&mut w, HOUR, CAP - 70_000);
    until("woken", || w.cloud.count("wake") == wakes + 1);
    let r = read(&w, &id);
    let most = r["cap"].as_i64().unwrap() - r["since"].as_i64().unwrap();
    assert!((60_000..80_000).contains(&most), "{most}");
    asleep(&w, &id);
    assert!(read(&w, &id)["autoRan"].as_i64().unwrap() > CAP - 70_000);
    // And the next day again; a person's wake is not of it.
    due(&mut w, DAY, CAP);
    until("woken", || w.cloud.count("wake") == wakes + 2);
    asleep(&w, &id);
    assert!(read(&w, &id)["autoRan"].as_i64().unwrap() < CAP / 2);
    due(&mut w, HOUR, CAP);
    w.send(&id, "two").unwrap();
    assert_eq!(read(&w, &id)["autoRan"], CAP);
    let r = read(&w, &id);
    let most = r["cap"].as_i64().unwrap() - r["since"].as_i64().unwrap();
    assert_eq!((most, w.times("two")), (CAP, 1));
}

/// One that never lets go is not woken for as long as its move waits.
#[test]
fn a_move_wakes_a_box_twice_and_then_waits_for_a_person() {
    let w = World::with(|p| p.idle_min = 120);
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let it = id.clone();
    w.call(move |s| async move { s.manager.move_workspace(&it, "", false).await })
        .unwrap();
    pause(2);
    // It ends instead, and again each time.
    for _ in 0..20 {
        let no = Error::Rejected("not now".into());
        w.cloud.faults.lock().push_back(("wake", no));
    }
    let wakes = w.cloud.count("wake");
    w.cloud.stop(&w.cloud.names()[0]);
    let away = || w.call(|s| async move { s.manager.list_moves().await.unwrap() });
    until("away", || away().iter().any(|m| !m.waits.is_empty()));
    until("it says so", || {
        let moves = w.call(|s| async move { s.manager.list_moves().await.unwrap() });
        moves.iter().any(|m| m.waits.contains("you:"))
    });
    // And once for its save.
    let n = w.cloud.count("wake") - wakes;
    assert!(n <= 3, "{n}");
    // A person wakes it, and it goes on.
    *w.cloud.pace.lock() = Duration::ZERO;
    w.cloud.faults.lock().clear();
    w.act(&id, SandboxAction::Wake).unwrap();
    let seen = || format!("{:?} {:?}", away(), w.sandbox(&id));
    until_seen("here", || w.m.owns(&id), seen);
}

/// Each has a disk that may cost, however few of them run, and whoever makes them.
#[test]
fn there_are_so_many_sandboxes_and_no_more() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    asleep(&w, &id);
    w.cloud.down.store(true, Ordering::Relaxed);
    w.m.kill();
    let file = record(&w, &id);
    let one: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let mut files = Vec::new();
    for (n, c) in "23456789abcdefghjkmnp".chars().enumerate() {
        let other = format!("{}{c}", &id[..id.len() - 1]);
        if other == id || files.len() == 19 {
            continue;
        }
        let mut r = one.clone();
        r["workspace"] = other.as_str().into();
        r["workspaces"] = vec![other.clone()].into();
        r["machine"] = format!("{n:032x}").into();
        r["name"] = format!("s-{n:010x}").into();
        files.push(file.with_file_name(format!("{other}.json")));
        std::fs::write(files.last().unwrap(), r.to_string()).unwrap();
    }
    w.m.boot();
    let no = w.start_with(|_| {}).unwrap_err().message;
    assert!(no.contains("20 sandboxes") && no.contains("Delete"), "{no}");
    let choice = &w.m.all().machines.sandboxes().choices[0];
    assert!(choice.why_not.contains("20 sandboxes"), "{choice:?}");
    w.m.kill();
    std::fs::remove_file(&files[0]).unwrap();
    w.m.boot();
    w.start_with(|_| {}).unwrap();
}
