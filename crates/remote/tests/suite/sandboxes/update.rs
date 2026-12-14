//! Boxes take the Manager's host when it is another one: on waking, and while they run once no
//! agent works.

use super::*;

/// The one box's.
fn with_box<T>(w: &World, f: impl FnOnce(&mut cloud::Box_) -> T) -> T {
    f(w.cloud.boxes.lock().values_mut().next().expect("a box"))
}

#[test]
fn an_old_host_is_replaced_before_it_wakes() {
    let w = World::new();
    let id = w.start("first");
    w.safe(&id);
    w.did("first");
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    // A Manager that was updated meanwhile, and the box's environment of an older one.
    with_box(&w, |b| {
        b.installed = false;
        b.files.remove(".recur-env");
    });
    w.send(&id, "then").unwrap();
    assert_eq!(w.times("then"), 1);
    with_box(&w, |b| {
        assert!(b.installed);
        assert_eq!(b.installs.last(), Some(&false), "before its host ran");
        assert!(b.files.contains_key(".recur-env"));
        assert!(!b.exposed, "behind its rule");
    });
}

#[test]
fn a_box_that_runs_takes_the_new_host_once_its_agent_is_done() {
    let mut w = World::with(|p| p.idle_min = 120);
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("long");
    w.safe(&id);
    w.did("long");
    with_box(&w, |b| b.installed = false);
    // The Manager comes back updated while the agent works.
    w.reboot();
    std::thread::sleep(Duration::from_millis(500));
    with_box(&w, |b| assert!(!b.installed, "not while its agent works"));
    let wakes = w.cloud.count("wake");
    *w.cloud.pace.lock() = Duration::ZERO;
    until("updated", || with_box(&w, |b| b.installed));
    with_box(&w, |b| {
        assert_eq!(b.installs.last(), Some(&true), "while it ran");
        assert!(!b.exposed, "behind its rule");
    });
    w.send(&id, "after").unwrap();
    assert_eq!(w.times("after"), 1);
    assert_eq!(w.state(&id), Some(SandboxState::Running));
    assert_eq!(
        w.cloud.count("wake"),
        wakes,
        "the new host started by the update"
    );
}

#[test]
fn a_newer_host_is_kept() {
    let w = World::new();
    let id = w.start("first");
    w.safe(&id);
    w.did("first");
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    let before = with_box(&w, |b| {
        b.newer = true;
        b.installs.len()
    });
    w.send(&id, "then").unwrap();
    assert_eq!(w.times("then"), 1);
    with_box(&w, |b| {
        assert_eq!(b.installs.len(), before, "never an older one")
    });
}

#[test]
fn a_box_whose_rule_keeps_out_what_the_host_needs_says_so() {
    let mut w = World::with(|p| p.idle_min = 120);
    let id = w.start("first");
    w.safe(&id);
    w.did("first");
    with_box(&w, |b| {
        b.installed = false;
        b.blocks = true;
    });
    w.reboot();
    until("said", || {
        w.sandbox(&id)
            .is_some_and(|b| b.now.contains("couldn't update this sandbox"))
    });
    with_box(&w, |b| {
        assert!(!b.installed && b.node.is_some(), "the old host runs on")
    });
    w.send(&id, "still").unwrap();
    assert_eq!(w.times("still"), 1);
}
