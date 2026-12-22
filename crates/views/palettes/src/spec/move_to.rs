//! "Move to…": the machines, what is said about each, and what is asked before a move.

use std::sync::Arc;

use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_services::AppEvent;
use recur_services::api::{SandboxChoice, TermInfo};
use recur_services::events::MachinesChanged;
use recur_services::fake::{Overrides, Seed};
use recur_services::machines::MachineState;

use super::harness::*;

const WS: &str = "LOOP-2231";

type Started = Arc<Mutex<Vec<(String, String, bool)>>>;

fn started(opts: Overrides) -> (Overrides, Started) {
    let log = Started::default();
    let l = Arc::clone(&log);
    let opts = opts.move_workspace(move |_, (id, machine, stop)| {
        l.lock().push((id.clone(), machine, stop));
        Ok(id)
    });
    (opts, log)
}

/// With `mini` and an offline `big box`.
fn machines(s: &mut S) -> (String, String) {
    let mini = s.add_machine("mini", MachineState::Connected, Seed::e2e());
    let away = s.add_machine("big box", MachineState::Offline("gone".into()), Seed::e2e());
    (mini, away)
}

#[gpui::test]
fn an_idle_workspace_goes_at_once(cx: &mut TestAppContext) {
    let (opts, log) = started(Overrides::default().list_terminals(|_, _| Ok(Vec::new())));
    let mut s = boot(cx, |_| {}, opts);
    let (mini, away) = machines(&mut s);
    s.open_workspace(WS);
    s.state.update(s.cx, |s, cx| {
        s.workspaces_running.clear();
        s.open_move(WS, cx);
    });
    s.settle();
    assert!(s.has("move-palette") && s.input_focused());
    assert!(s.has(&format!("move-{mini}")) && s.has(&format!("move-{away}")));
    assert!(!s.has("move-here"), "it is there");
    // One that is away is not picked.
    s.click(&format!("move-{away}"));
    assert!(s.has("move-palette") && log.lock().is_empty());
    s.click(&format!("move-{mini}"));
    assert!(!s.has("move-palette"));
    assert_eq!(*log.lock(), [(WS.to_owned(), mini, false)]);
}

#[gpui::test]
fn what_runs_is_named_and_asked_about(cx: &mut TestAppContext) {
    let dev = TermInfo {
        id: "t1".into(),
        title: "pnpm dev".into(),
        busy: true,
        ..TermInfo::default()
    };
    let idle = TermInfo {
        id: "t2".into(),
        title: "zsh".into(),
        ..TermInfo::default()
    };
    let opts = Overrides::default().list_terminals(move |_, _| Ok(vec![dev.clone(), idle.clone()]));
    let (opts, log) = started(opts);
    let mut s = boot(cx, |_| {}, opts);
    let (mini, _) = machines(&mut s);
    s.open_workspace(WS);
    s.state.update(s.cx, |s, cx| {
        s.workspaces_running.insert(WS.into());
        s.open_move(WS, cx);
    });
    s.settle();
    s.keys("enter");
    assert!(s.has("move-notes"));
    assert!(s.has("move-later") && s.has("move-now"));
    // Escape goes back to the machines.
    s.keys("escape");
    assert!(s.has(&format!("move-{mini}")));
    s.keys("enter");
    s.keys("down");
    s.keys("enter");
    assert_eq!(*log.lock(), [(WS.to_owned(), mini, true)], "stop and move");
}

#[gpui::test]
fn the_go_to_palette_and_the_row_open_it(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    s.open_workspace(WS);
    s.state.update(s.cx, |s, cx| s.open_move(WS, cx));
    s.settle();
    assert!(!s.has("move-palette"), "there is nowhere to go");
    machines(&mut s);
    s.keys("secondary-k");
    s.type_text("move workspace");
    s.keys("enter");
    assert!(s.has("move-palette"));
}

/// Docker with two profiles, Vercel with two that are full, and Incus with one.
fn providers(s: &mut S) {
    let choice = |provider: &str, profile: &str, why: &str| SandboxChoice {
        provider: provider.into(),
        profile: profile.into(),
        name: format!("{profile} box"),
        provider_name: match provider {
            "p1" => "Docker".into(),
            "p2" => "Vercel".into(),
            _ => "Incus".into(),
        },
        cpus: 2,
        memory_mb: 4096,
        why_not: why.into(),
        ..SandboxChoice::default()
    };
    let full = "4 sandboxes run, which is the limit.";
    s.fake.machines().sandboxes.lock().choices = vec![
        choice("p1", "small", ""),
        choice("p1", "big", ""),
        choice("p2", "small", full),
        choice("p2", "big", full),
        choice("p3", "tiny", ""),
    ];
    s.fake.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        sandboxes: true,
        ..Default::default()
    }));
    s.settle();
}

fn open_with_sandboxes(cx: &mut TestAppContext) -> (S<'_>, Started) {
    let (opts, log) = started(Overrides::default().list_terminals(|_, _| Ok(Vec::new())));
    let mut s = boot(cx, |_| {}, opts);
    machines(&mut s);
    providers(&mut s);
    s.open_workspace(WS);
    s.state.update(s.cx, |s, cx| {
        s.workspaces_running.clear();
        s.open_move(WS, cx);
    });
    s.settle();
    (s, log)
}

#[gpui::test]
fn a_sandbox_is_a_provider_then_a_profile(cx: &mut TestAppContext) {
    let (mut s, log) = open_with_sandboxes(cx);
    assert!(s.has("move-sandbox:p1") && s.has("move-sandbox:p2") && s.has("move-sandbox:p3"));
    assert!(!s.has("move-sandbox:p1/small"), "one row a provider");
    // A provider whose profiles are all full is not picked.
    s.click("move-sandbox:p2");
    assert!(s.has("move-sandbox:p2") && !s.has("move-back"));
    s.click("move-sandbox:p1");
    assert!(s.has("move-sandbox:p1/small") && s.has("move-sandbox:p1/big"));
    assert!(s.has("move-back") && !s.has("move-sandbox:p2"));
    s.click("move-back");
    assert!(s.has("move-sandbox:p2") && !s.has("move-sandbox:p1/big"));
    s.click("move-sandbox:p1");
    s.click("move-sandbox:p1/big");
    assert!(s.has("move-later") && s.has("move-fork"));
    // Escape goes back a step at a time.
    s.keys("escape");
    assert!(s.has("move-sandbox:p1/big"));
    s.keys("escape");
    assert!(s.has("move-sandbox:p1") && !s.has("move-sandbox:p1/big"));
    s.keys("escape");
    assert!(!s.has("move-palette"));
    // One profile is picked with its provider.
    s.state.update(s.cx, |s, cx| s.open_move(WS, cx));
    s.click("move-sandbox:p3");
    assert!(s.has("move-later"));
    s.click("move-later");
    assert_eq!(
        *log.lock(),
        [(WS.to_owned(), "sandbox:p3/tiny".to_owned(), false)]
    );
}

#[gpui::test]
fn typing_finds_providers_and_profiles(cx: &mut TestAppContext) {
    let (mut s, log) = open_with_sandboxes(cx);
    s.type_text("dock");
    assert!(s.has("move-sandbox:p1") && !s.has("move-sandbox:p2"));
    s.keys("enter");
    assert!(s.has("move-sandbox:p1/small"), "into the provider");
    s.keys("escape");
    // A profile's name lists it with its provider, past the full ones.
    s.fill("small");
    assert!(s.has("move-sandbox:p1/small") && s.has("move-sandbox:p2/small"));
    assert!(!s.has("move-sandbox:p1") && !s.has("move-sandbox:p1/big"));
    s.keys("enter");
    assert!(s.has("move-later"));
    s.keys("escape");
    assert!(s.has("move-sandbox:p1/small"), "back to what was typed");
    s.keys("enter");
    s.keys("enter");
    assert_eq!(
        *log.lock(),
        [(WS.to_owned(), "sandbox:p1/small".to_owned(), false)]
    );
}
