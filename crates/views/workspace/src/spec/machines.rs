//! A workspace on another machine: its models, and what is off while the machine is out of reach.

use std::sync::Arc;

use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_domain::PermissionRequest;
use recur_services::api::{
    ModelChoice, ModelGroup, MoveStep, Sandbox, SandboxAction, SandboxState, SaveStatus,
    WorkspaceMove,
};
use recur_services::events::MachinesChanged;
use recur_services::fake::{Overrides, Seed};
use recur_services::machines::{Known, MachineState, WorkspaceCopy};
use recur_services::{AppEvent, Error};

use super::harness::*;

fn catalog(model: &str) -> Vec<ModelGroup> {
    vec![ModelGroup {
        provider: "claude-code".into(),
        label: "Claude Code".into(),
        models: vec![ModelChoice {
            model_ref: format!("claude-code/{model}"),
            label: model.into(),
            ..Default::default()
        }],
    }]
}

/// `mini` with the seed's rows, its workspace [`WS`] open.
fn on_mini<'a>(cx: &'a mut TestAppContext, opts: Overrides) -> (H<'a>, String, String) {
    let (mut h, key, id) = with_mini(cx, opts);
    h.open(&id);
    (h, key, id)
}

/// [`on_mini`], with nothing of `mini` opened yet.
fn with_mini<'a>(cx: &'a mut TestAppContext, opts: Overrides) -> (H<'a>, String, String) {
    let mut h = boot(cx, opts);
    let key = h
        .fake
        .add_machine("mini", MachineState::Connected, Seed::e2e());
    let known = Known {
        settings: h.fake.with_seed(|s| s.settings.clone()),
        models: catalog("mini-model"),
        ..Known::default()
    };
    h.fake.machines().set_known(&key, known);
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        machine: key.clone(),
        rows: true,
        ..Default::default()
    }));
    let id = format!("{key}~{WS}");
    (h, key, id)
}

fn offline(h: &mut H, key: &str) {
    h.fake
        .set_machine_state(key, MachineState::Offline("gone".into()));
    h.settle();
}

#[gpui::test]
fn a_chat_offers_its_own_machines_models(cx: &mut TestAppContext) {
    let (mut h, ..) = on_mini(cx, Overrides::default());
    h.read(|v, _| {
        let refs: Vec<_> = v.catalog_models.iter().map(|m| m.r#ref.as_str()).collect();
        assert_eq!(refs, ["claude-code/mini-model"]);
    });
}

#[gpui::test]
fn a_new_chat_asks_its_machine_for_models_again(cx: &mut TestAppContext) {
    let (mut h, key, _) = on_mini(cx, Overrides::default());
    h.fake.machines().known_refreshed.lock().clear();
    h.click("wsv-chat-new");
    assert_eq!(*h.fake.machines().known_refreshed.lock(), [key]);
}

#[gpui::test]
fn an_offline_chat_keeps_the_draft_and_sends_nothing(cx: &mut TestAppContext) {
    let sent = Arc::new(Mutex::new(0));
    let s = Arc::clone(&sent);
    let (mut h, key, _) = on_mini(
        cx,
        Overrides::default().send_workspace_message(move |_, _| {
            *s.lock() += 1;
            Ok("ok".into())
        }),
    );
    h.fill("keep me");
    assert!(h.has("chat-send"));
    offline(&mut h, &key);
    let strip = "offline=mini is offline.";
    assert!(h.has(strip), "the reason is visible");
    assert!(h.has("chat-send-disabled"));
    h.focus_composer();
    h.keys("enter");
    assert_eq!(*sent.lock(), 0);
    assert_eq!(h.input(), "keep me");
    assert!(h.toasts().iter().any(|t| t.contains("mini is offline")));

    h.fake.set_machine_state(&key, MachineState::Connected);
    h.settle();
    assert!(!h.has(strip));
    h.click("chat-send");
    assert_eq!(*sent.lock(), 1, "works again without reopening");
}

#[gpui::test]
fn a_send_that_may_have_run_says_so_and_gives_the_text_back(cx: &mut TestAppContext) {
    const WHY: &str =
        "The connection to the host was lost: this may or may not have run. Check before retrying.";
    let (mut h, ..) = on_mini(
        cx,
        Overrides::default().send_workspace_message(|_, _| Err(Error::new(WHY))),
    );
    h.fill("do it");
    h.click("chat-send");
    assert!(
        h.toasts()
            .iter()
            .any(|t| t.contains("may or may not have run"))
    );
    assert_eq!(h.input(), "do it");
}

#[gpui::test]
fn a_permission_waits_for_its_machine(cx: &mut TestAppContext) {
    let answered = Arc::new(Mutex::new(0));
    let a = Arc::clone(&answered);
    let (mut h, key, id) = on_mini(
        cx,
        Overrides::default().answer_permission(move |_, _| {
            *a.lock() += 1;
            Ok(())
        }),
    );
    offline(&mut h, &key);
    let request = PermissionRequest {
        id: format!("{key}~p1"),
        workspace_id: id,
        agent_code: "PA".into(),
        tool: "Bash".into(),
        ..Default::default()
    };
    let rid = request.id.clone();
    h.state.update(h.cx, |s, cx| {
        s.permission_requests.push(request);
        s.answer_permission(&rid, true, "", false, cx);
    });
    h.settle();
    assert_eq!(*answered.lock(), 0);
    h.state
        .read_with(h.cx, |s, _| assert_eq!(s.permission_requests.len(), 1));
    h.fake.set_machine_state(&key, MachineState::Connected);
    h.settle();
    h.state
        .update(h.cx, |s, cx| s.answer_permission(&rid, true, "", false, cx));
    h.settle();
    assert_eq!(*answered.lock(), 1);
}

fn moving(id: &str, to: &str, step: MoveStep) -> WorkspaceMove {
    WorkspaceMove {
        workspace_id: id.into(),
        to: to.into(),
        to_name: "mini".into(),
        step,
        now: "Sending it, 40%".into(),
        can_cancel: matches!(step, MoveStep::Preparing | MoveStep::Turn),
        ..WorkspaceMove::default()
    }
}

fn say(h: &mut H, moves: Vec<WorkspaceMove>) {
    *h.fake.machines().moves.lock() = moves;
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        moves: true,
        ..Default::default()
    }));
    h.settle();
}

#[gpui::test]
fn a_move_covers_the_main_pane_and_follow_ups_wait(cx: &mut TestAppContext) {
    let sent = Arc::new(Mutex::new(0));
    let (s, cancelled) = (Arc::clone(&sent), Arc::new(Mutex::new(Vec::new())));
    let c = Arc::clone(&cancelled);
    let opts = Overrides::default()
        .send_workspace_message(move |_, _| {
            *s.lock() += 1;
            Ok("ok".into())
        })
        .cancel_move(move |_, id| {
            c.lock().push(id);
            Ok(())
        });
    let (mut h, _, id) = on_mini(cx, opts);
    let key = h
        .fake
        .add_machine("big box", MachineState::Connected, Seed::e2e());
    let ws = id.as_str();

    // The main pane says where it goes, and what is sent meanwhile waits for it to be there.
    say(&mut h, vec![moving(ws, &key, MoveStep::Preparing)]);
    assert!(h.has("wsv-creating") && h.has("moving=Moving to big box"));
    h.fill("queued meanwhile");
    h.click("chat-send");
    assert_eq!(*sent.lock(), 0);
    h.click("move-cancel");
    assert_eq!(*cancelled.lock(), [ws]);

    // Held, it takes nothing, and the draft stays.
    say(&mut h, vec![moving(ws, &key, MoveStep::Handover)]);
    h.fill("still here");
    assert!(h.has("chat-send-disabled"));
    assert!(!h.has("move-cancel"));
    assert_eq!(h.input(), "still here");
    assert_eq!(*sent.lock(), 0);

    say(&mut h, Vec::new());
    assert!(!h.has("move-cancel") && !h.has("wsv-creating"));
    assert_eq!(*sent.lock(), 1);
    h.click("chat-send");
    assert_eq!(*sent.lock(), 2);

    // One that stopped says why, until it is put away.
    let failed = WorkspaceMove {
        error: "These cannot be carried: .env".into(),
        ..moving(ws, &key, MoveStep::Failed)
    };
    say(&mut h, vec![failed]);
    assert!(h.has("move-failed"));
    h.click("move-dismiss");
    assert_eq!(cancelled.lock().len(), 2);
}

#[gpui::test]
fn a_copy_is_kept_or_discarded_by_a_person(cx: &mut TestAppContext) {
    let mut h = boot(cx, Overrides::default());
    let key = h
        .fake
        .add_machine("mini", MachineState::Connected, Seed::e2e());
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        rows: true,
        ..Default::default()
    }));
    h.open(WS);
    let copy = WorkspaceCopy {
        machine: key.clone(),
        generation: 2,
        lost: true,
        at: 1,
    };
    *h.fake.machines().copies.lock() = vec![copy.clone()];
    say(&mut h, Vec::new());
    assert!(h.has(&format!("copy:{key}")));
    h.click("copy-discard");
    assert!(
        h.fake.machines().ended.lock().is_empty(),
        "it asks once more"
    );
    h.click("copy-discard");
    assert_eq!(*h.fake.machines().ended.lock(), [(key.clone(), false)]);
    assert!(!h.has(&format!("copy:{key}")));

    *h.fake.machines().copies.lock() = vec![copy];
    say(&mut h, Vec::new());
    h.click("copy-keep");
    assert_eq!(h.fake.machines().ended.lock()[1], (key, true));
}

#[gpui::test]
fn a_lost_machines_workspace_offers_its_save(cx: &mut TestAppContext) {
    let saved = Overrides::default().save_status(|_, _| {
        Ok(SaveStatus {
            saved_at: 1,
            keeper: "Laptop".into(),
            ..SaveStatus::default()
        })
    });
    let (mut h, key, id) = on_mini(cx, saved);
    offline(&mut h, &key);
    assert!(h.has("recover-open"));
    h.click("recover-open");
    h.state.read_with(h.cx, |s, _| {
        let to = s.overlays.move_to.clone().expect("open");
        assert!(to.recover && to.workspace_id == id);
    });
}

/// The sandbox of workspace `id` on machine `key`, asleep after a minute's run unless `f` says.
fn show_box(h: &mut H, key: &str, id: &str, f: &dyn Fn(&mut Sandbox)) {
    let mut x = Sandbox {
        workspace_id: id.into(),
        machine: key.into(),
        profile_name: "Small".into(),
        ran: 60_000,
        ..Sandbox::default()
    };
    f(&mut x);
    let up = match x.since {
        0 => MachineState::Offline("asleep".into()),
        _ => MachineState::Connected,
    };
    h.fake.machines().sandboxes.lock().boxes = vec![x];
    h.fake.set_machine_state(key, up);
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        sandboxes: true,
        rows: true,
        ..Default::default()
    }));
    h.settle();
}

#[gpui::test]
fn a_waking_sandbox_says_so_in_the_chat_and_over_the_panes(cx: &mut TestAppContext) {
    let acted = Arc::new(Mutex::new(Vec::new()));
    let a = Arc::clone(&acted);
    let opts = Overrides::default().sandbox_action(move |_, (_, act): (String, SandboxAction)| {
        a.lock().push(act);
        Ok(())
    });
    let (mut h, key, id) = on_mini(cx, opts);
    let status = |h: &mut H| {
        h.read(|v, cx| {
            let p = v.chat.read(cx).props();
            (p.status_text.clone(), p.turn_started_at)
        })
    };
    let waking = |x: &mut Sandbox| {
        (x.state, x.profile_name, x.provider_name) =
            (SandboxState::Starting, "Tiny".into(), "E2B".into());
    };

    // A first start is not a wake.
    show_box(&mut h, &key, &id, &|x| {
        (x.state, x.ran) = (SandboxState::Starting, 0)
    });
    assert_eq!(status(&mut h).0, "");

    // A message was sent to it asleep, and it wakes: the clock counts from the send.
    show_box(&mut h, &key, &id, &|x| x.state = SandboxState::Finished);
    let sent_at = crate::view::now_ms() - 1000;
    h.with(|v, cx| {
        let k = v.active_key();
        v.sending_by_key.insert(k.clone(), true);
        v.turn_started_at_by_key.insert(k, sent_at);
        v.touch(cx);
    });
    show_box(&mut h, &key, &id, &waking);
    assert_eq!(status(&mut h), ("Waking the sandbox".into(), sent_at));

    // The panes say so only once it is slow, and Cancel puts it back to sleep.
    assert!(!h.has("wsv-sandbox-waking"));
    h.wait(2000);
    assert!(h.has("wsv-sandbox-waking"), "after 2 s");
    h.click("wsv-wake-cancel");
    assert_eq!(acted.lock().last(), Some(&SandboxAction::Sleep));

    // Up: the turn's own clock starts, and the panes are clear.
    let now = crate::view::now_ms();
    show_box(&mut h, &key, &id, &|x| {
        (x.state, x.since) = (SandboxState::Running, now)
    });
    assert!(!h.has("wsv-sandbox-waking"));
    let (said, started) = status(&mut h);
    assert!(said.is_empty() && started >= now, "{said} {started}");
}

#[gpui::test]
fn a_sandbox_has_no_strip_and_what_is_done_wakes_it(cx: &mut TestAppContext) {
    let acted = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::new(Mutex::new(0));
    let (a, s) = (Arc::clone(&acted), Arc::clone(&sent));
    let opts = Overrides::default()
        .sandbox_action(move |_, (_, act): (String, SandboxAction)| {
            a.lock().push(act);
            Ok(())
        })
        .send_workspace_message(move |_, _| {
            *s.lock() += 1;
            Ok("ok".into())
        });
    let (mut h, key, id) = on_mini(cx, opts);
    let show = |h: &mut H, f: &dyn Fn(&mut Sandbox)| show_box(h, &key, &id, f);
    // What it does, and what can be done to it, is in its card under the title bar.
    for state in [
        SandboxState::Running,
        SandboxState::Finished,
        SandboxState::Starting,
        SandboxState::Failed,
        SandboxState::Lost,
    ] {
        show(&mut h, &|x| x.state = state);
        assert!(!h.has(&format!("sandbox={state:?}")), "{state:?}");
    }

    // Asleep: what is done wakes it, so nothing is refused.
    show(&mut h, &|x| x.state = SandboxState::Finished);
    h.fill("go on");
    h.click("chat-send");
    assert_eq!(*sent.lock(), 1);

    // While the worktree is made, the center pane says it and calls it off.
    show(&mut h, &|x| (x.state, x.ran) = (SandboxState::Starting, 0));
    h.state.update(h.cx, |s, cx| {
        let mut ws = s.workspace(&id).cloned().unwrap();
        (ws.phase, ws.worktree_path) = ("creating".into(), String::new());
        s.put_workspace(ws, cx);
    });
    h.settle();
    assert!(h.has("wsv-creating"), "overlay");
    h.click("wsv-sandbox-cancel");
    assert_eq!(acted.lock().last(), Some(&SandboxAction::Cancel));

    // Lost: nothing is sent to it.
    show(&mut h, &|x| (x.state, x.saved) = (SandboxState::Lost, true));
    h.read(|v, cx| assert_eq!(v.chat.read(cx).props().placeholder, "Sandbox lost"));
    h.fill("keep me");
    h.focus_composer();
    h.keys("enter");
    assert_eq!(*sent.lock(), 1);
    assert_eq!(h.input(), "keep me");
}

#[gpui::test]
fn what_no_reachable_machine_runs_does_not_look_busy(cx: &mut TestAppContext) {
    let (mut h, key, id) = on_mini(cx, Overrides::default());
    let code = h.read(|v, _| v.active_code());
    h.dispatch(AppEvent::AgentUpdated(
        recur_services::events::AgentUpdated {
            workspace_id: id.clone(),
            agent_id: format!("{id}-{code}"),
            status: "working".into(),
            ..Default::default()
        },
    ));
    h.settle();
    let busy = |h: &mut H| h.read(|v, cx| v.chat.read(cx).props().sending);
    assert!(busy(&mut h));
    offline(&mut h, &key);
    assert!(!busy(&mut h));
    h.read(|v, cx| {
        assert_eq!(v.chat.read(cx).props().status_text, "");
        assert!(!v.state.read(cx).workspaces_running.contains(&id));
    });
    h.fake.set_machine_state(&key, MachineState::Connected);
    h.settle();
    assert!(busy(&mut h), "as it was");
}

#[gpui::test]
fn a_machine_out_of_reach_does_not_toast_what_the_panels_read(cx: &mut TestAppContext) {
    let away = || Error {
        message: "It is not running.".into(),
        kind: recur_services::ErrorKind::Unreached,
    };
    let opts = Overrides::default()
        .list_findings(move |_, _| Err(away()))
        .list_artifacts(move |_, _| Err(away()));
    let (mut h, ..) = on_mini(cx, opts);
    assert!(h.toasts().is_empty(), "{:?}", h.toasts());
}

/// Recur opened on a chat of `mini` before it reached `mini`.
#[gpui::test]
fn a_chat_opened_before_its_machine_connects_keeps_its_target(cx: &mut TestAppContext) {
    let up = Arc::new(Mutex::new(true));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let away = {
        let up = Arc::clone(&up);
        move || match *up.lock() {
            true => Ok(()),
            false => Err(Error {
                message: "not connected to the host".into(),
                kind: recur_services::ErrorKind::Unreached,
            }),
        }
    };
    let (a, s) = (away.clone(), Arc::clone(&sent));
    let opts = Overrides::default()
        .list_workspace_chats(move |_, _| {
            away()?;
            let tab = |code: &str| recur_domain::WorkspaceChatTab {
                code: code.into(),
                title: format!("Chat {code}"),
                ..Default::default()
            };
            Ok(vec![tab("PA"), tab("PA2")])
        })
        .workspace_chat_selection(move |_, _| {
            a()?;
            Ok(Default::default())
        })
        .send_workspace_message(move |_, args| {
            s.lock().push(format!("{args:?}"));
            Ok("ok".into())
        });
    let (mut h, key, id) = on_mini(cx, opts);
    h.select_tab("PA2");

    *up.lock() = false;
    h.fake.set_machine_state(&key, MachineState::Connecting);
    h.reload(&id);
    assert!(h.codes().is_empty(), "no made-up tab: {:?}", h.codes());
    assert!(h.has("offline=Connecting to mini…"));
    assert!(h.toasts().is_empty(), "{:?}", h.toasts());
    assert_eq!(h.active(), "PA2");
    h.fill("for the second chat");

    // Connected, and its tabs are still on their way: nothing is sent to what is not shown.
    h.fake.set_machine_state(&key, MachineState::Connected);
    h.settle();
    h.focus_composer();
    h.keys("enter");
    assert!(sent.lock().is_empty());

    *up.lock() = true;
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        machine: key,
        missed: true,
        ..Default::default()
    }));
    h.settle();
    assert_eq!(h.codes(), ["PA", "PA2"]);
    assert_eq!(
        (h.active(), h.input()),
        ("PA2".into(), "for the second chat".into())
    );
    h.focus_composer();
    h.keys("enter");
    let sent = sent.lock();
    assert!(sent.len() == 1 && sent[0].contains("PA2"), "{sent:?}");
}

/// Recur quits with a file, a split and the terminal open on a chat of `mini`, and starts again: until it
/// reached `mini`, every call to it fails.
fn restarts_out_of_reach(cx: &mut TestAppContext, saved_at_quit: bool) {
    let session = || recur_services::api::EditorSession {
        open_files: Some(vec!["src/main.go".into(), "src/side.go".into()]),
        selected_path: "src/main.go".into(),
        split_path: "src/side.go".into(),
        ..Default::default()
    };
    let term = |ws: String| recur_term::Info {
        id: "sess-1".into(),
        workspace_id: ws,
        title: "zsh".into(),
        ..Default::default()
    };
    let read = Arc::new(Mutex::new(Vec::new()));
    let r = Arc::clone(&read);
    let opts = Overrides::default()
        .get_editor_session(move |_, _| Ok((!saved_at_quit).then(session)))
        .list_terminals(move |_, ws| Ok(vec![term(ws)]))
        .read_file(move |_, (_, _, path)| {
            r.lock().push(path.clone());
            Ok(recur_domain::FileContent {
                path,
                content: "package main".into(),
                size: 12,
                ..Default::default()
            })
        });
    let (mut h, key, id) = with_mini(cx, opts);
    let ws = id.clone();
    h.state.update(h.cx, |s, cx| {
        s.set_terminal_dock_open(&ws, true, cx);
        if saved_at_quit {
            s.storage_mut().set(
                &format!("recur.editorSession.quit:{ws}"),
                r#"{"openFiles":["src/main.go","src/side.go"],"selectedPath":"src/main.go","splitPath":"src/side.go"}"#,
            );
        }
    });

    h.fake.set_machine_state(&key, MachineState::Connecting);
    read.lock().clear();
    *h.fake.machines().cut_off.lock() = Some(Vec::new());
    h.reload(&id);
    h.state
        .update(h.cx, |s, cx| s.set_terminal_dock_open(&ws, true, cx));
    // Looked at before a toast goes away, for longer than the files are listed again.
    for _ in 0..200 {
        assert!(h.toasts().is_empty(), "{:?}", h.toasts());
        h.wait(500);
    }
    let failed = h.fake.machines().cut_off.lock().take().unwrap();
    for method in ["git_status", "list_terminals", "list_workspace_chats"] {
        assert!(failed.contains(&method), "{method}: {failed:?}");
    }
    assert_eq!(failed.contains(&"read_file"), saved_at_quit, "{failed:?}");

    h.fake.set_machine_state(&key, MachineState::Connected);
    h.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        machine: key,
        missed: true,
        ..Default::default()
    }));
    h.wait(1000);
    assert!(h.toasts().is_empty(), "{:?}", h.toasts());
    assert!(!h.codes().is_empty(), "the chats");
    assert!(h.has("term-pane:sess-1"), "the terminal");
    for path in ["src/main.go", "src/side.go"] {
        assert!(read.lock().contains(&path.to_owned()), "{path}");
    }
    assert!(h.has("obs-editor-pane:split"), "the split");
}

#[gpui::test]
fn a_restart_before_the_machine_connects_is_quiet_and_catches_up(cx: &mut TestAppContext) {
    restarts_out_of_reach(cx, false);
}

#[gpui::test]
fn a_restart_with_tabs_kept_at_quit_is_quiet_and_catches_up(cx: &mut TestAppContext) {
    restarts_out_of_reach(cx, true);
}
