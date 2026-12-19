//! Loop engage tests through `send_loop_chat_message`: one chat = one loop,
//! engage without a conductor turn, the planner's rename nudge, attachments,
//! refused launches, owner stamping, and `start_chat_loop_walk` against closed
//! tabs. The run-lock, retry sentinel and tab list/close cases go through
//! `SendWorkspaceMessage` / `CloseWorkspaceChat` and are in `chat::tests`.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use recur_agent::attach::marker;
use recur_agent_tools::names::mcp;
use recur_domain::{AgentRole, ChatAttachment, Checkpoint, WorkspaceState};

use crate::app_chat::APP_REPORT_ARMED;
use crate::codes::PAIR_AGENT_CODE;
use crate::loops::Walk;
use crate::loops::test_support::*;
use crate::testing::{TempRepo, TestEngine, add_project, init_repo, wait_for};
use crate::turn::mirror::SessionMirror;
use crate::turn::test_support::maestro_fixture;
use crate::turn::transcript::content_items;

async fn scratch(t: &TestEngine, name: &str) -> (String, TempRepo) {
    let repo = init_repo();
    let proj = add_project(&t.store, &repo.path);
    let ws = t.engine.create_workspace(&proj, name, "").await.unwrap();
    (ws.id, repo)
}

async fn send(t: &TestEngine, ws: &str, code: &str, text: &str, display: &str) -> String {
    send_with(t, ws, code, text, &[], display).await
}

async fn send_with(
    t: &TestEngine,
    ws: &str,
    code: &str,
    text: &str,
    atts: &[ChatAttachment],
    display: &str,
) -> String {
    let rec = t.store.workspace(ws).unwrap();
    t.engine
        .send_loop_chat_message(rec, code, text, atts, display)
        .await
}

fn png(id: &str, name: &str) -> ChatAttachment {
    ChatAttachment {
        id: id.into(),
        name: name.into(),
        mime: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode([
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x00,
        ]),
    }
}

fn has_tool(spec: &recur_agent::TurnRequest, tool: &str) -> bool {
    spec.allowed_tools
        .as_ref()
        .is_some_and(|a| a.iter().any(|t| t == tool))
}

/// A settled loop workspace whose PA tab owns it.
async fn settled_owner(t: &TestEngine) -> (String, TempRepo) {
    let (ws, repo) = scratch(t, "scratch").await;
    t.store.update_workspace(&ws, |w| {
        w.run_started = true;
        w.loop_chat_code = PAIR_AGENT_CODE.into();
        w.state = WorkspaceState::Paused;
        w.phase = "idle".into();
    });
    t.engine.ensure_pair_agent(&ws, PAIR_AGENT_CODE, "");
    (ws, repo)
}

fn assert_closed_tab_did_not_start_walk(t: &TestEngine, ws: &str) {
    let rec = t.store.workspace(ws).unwrap();
    assert_eq!(rec.loop_chat_code, "");
    assert_ne!(rec.state, WorkspaceState::Failed, "{}", rec.phase);
    assert!(
        !matches!(rec.state, WorkspaceState::Planning | WorkspaceState::Coding),
        "closed tab walk started: {:?}",
        rec.state
    );
    assert_ne!(rec.state, WorkspaceState::Queued, "must not stay queued");
    assert!(t.engine.running_loop_by_id(ws).is_none());
    assert!(t.engine.running_loop_by_chat(ws, PAIR_AGENT_CODE).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_mode_engages_run_on_workspace() {
    let runner = CaptureScript::new(|_| maestro_fixture("engage-sess", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    assert!(!t.store.workspace(&ws).unwrap().has_run());
    let slots = take_slots(&t);
    t.engine.ensure_pair_agent(&ws, "PA", "");

    let reply = send(&t, &ws, "PA", "ship dark mode", "").await;
    for bad in [
        "Follow along",
        "already has a workflow",
        "I couldn't engage",
    ] {
        assert!(!reply.contains(bad), "{reply}");
    }
    let got = t.store.workspace(&ws).unwrap();
    assert!(got.has_run() && got.run_started, "{got:?}");
    assert_eq!(got.state, WorkspaceState::Queued);
    assert_eq!(got.goal, "scratch", "the existing workspace name");
    assert_eq!(got.loop_chat_code, "PA", "no singleton MA injection");

    t.engine.ensure_pair_agent(&ws, "PA2", "");
    let again = send(&t, &ws, "PA2", "converge the reviews", "").await;
    for bad in ["already running", "another workspace", "I couldn't engage"] {
        assert!(!again.contains(bad), "{again}");
    }
    assert_eq!(t.store.workspaces().len(), 1);
    assert!(t.engine.chat_loop_started(&ws, "PA2"));
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_loop_chat_starts_fresh_walk_from_entry() {
    let runner = ConvergeRunner::new(&[0]);
    let t = TestEngine::new(Some(runner.provider()));
    t.install_fixture_pack();
    let (ws, _repo) = scratch(&t, "scratch").await;
    t.store.update_workspace(&ws, |w| {
        w.run_started = true;
        w.loop_id = "test.loops.verify".into();
        w.loop_chat_code = "PA".into();
        w.state = WorkspaceState::Paused;
        w.phase = "idle".into();
        w.checkpoint = Some(Checkpoint {
            phase_id: "pr".into(),
            ..Checkpoint::default()
        });
    });
    t.engine.ensure_pair_agent(&ws, "PA", "");
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    t.engine
        .remember_chat_loop_policy(&ws, "PA2", "test.loops.converge", "test.policies.fail")
        .await;
    let reply = send(&t, &ws, "PA2", "fix the open findings", "").await;
    assert!(
        !reply.contains("already has a workflow") && !reply.contains("I couldn't engage"),
        "{reply}"
    );
    wait_for(
        Duration::from_secs(15),
        "fresh converge walk to review or idle",
        || {
            let got = t.store.workspace(&ws).unwrap();
            got.phase == "phase missing"
                || runner.counts().1 > 0
                || got.state == WorkspaceState::Reviewing
        },
    )
    .await;
    let got = t.store.workspace(&ws).unwrap();
    assert_ne!(got.phase, "phase missing", "reused the sibling checkpoint");
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_chat_rename_nudge_first_session() {
    let runner = CaptureScript::new(|_| maestro_fixture("loop-nudge", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "").await;
    let slots = take_slots(&t);
    send(&t, &ws, "PA", "add a dark-mode toggle", "").await;
    assert!(
        runner.with_role(AgentRole::Maestro).is_empty(),
        "first engage ran a conductor turn"
    );
    assert_eq!(
        t.store.workspace(&ws).unwrap().goal,
        "add a dark-mode toggle"
    );
    assert_eq!(t.engine.chat_tab_title(&ws, "PA"), "add a dark-mode toggle");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_mode_planner_rename_nudge() {
    struct Case {
        ws_name: &'static str,
        want_nudge: Vec<&'static str>,
        want_tools: Vec<&'static str>,
        no_nudge: Vec<&'static str>,
        no_tools: Vec<&'static str>,
    }
    let cases = [
        Case {
            ws_name: "",
            want_nudge: vec![
                "first session in this workspace",
                mcp::RENAME_WORKSPACE,
                mcp::RENAME_BRANCH,
                mcp::RENAME_SESSION,
            ],
            want_tools: vec![
                mcp::RENAME_WORKSPACE,
                mcp::RENAME_BRANCH,
                mcp::RENAME_SESSION,
            ],
            no_nudge: vec![],
            no_tools: vec![],
        },
        Case {
            ws_name: "scratch",
            want_nudge: vec!["first message in this chat"],
            want_tools: vec![mcp::RENAME_SESSION],
            no_nudge: vec![
                "first session in this workspace",
                mcp::RENAME_WORKSPACE,
                mcp::RENAME_BRANCH,
            ],
            no_tools: vec![mcp::RENAME_WORKSPACE, mcp::RENAME_BRANCH],
        },
    ];
    for c in cases {
        let runner = CaptureScript::new(|_| maestro_fixture("loop-planner-nudge", "OK."));
        let t = TestEngine::new(Some(runner.provider()));
        let (ws, _repo) = scratch(&t, c.ws_name).await;
        let reply = send(&t, &ws, "PA", "add a dark-mode toggle", "").await;
        assert!(!reply.contains("I couldn't engage"), "{reply}");
        let mut spec = None;
        wait_for(
            Duration::from_secs(10),
            "planner spec with rename nudge",
            || {
                spec = runner
                    .with_role(AgentRole::Maestro)
                    .into_iter()
                    .find(|s| !s.append_system_prompt.is_empty());
                spec.is_some()
            },
        )
        .await;
        let spec = spec.unwrap();
        for want in &c.want_nudge {
            assert!(
                spec.append_system_prompt.contains(want),
                "{}: missing {want}: {}",
                c.ws_name,
                spec.append_system_prompt
            );
        }
        for refuse in &c.no_nudge {
            assert!(
                !spec.append_system_prompt.contains(refuse),
                "{}: has {refuse}",
                c.ws_name
            );
        }
        for tool in &c.want_tools {
            assert!(has_tool(&spec, tool), "{}: missing {tool}", c.ws_name);
        }
        for tool in &c.no_tools {
            assert!(!has_tool(&spec, tool), "{}: has {tool}", c.ws_name);
        }
        t.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_engage_skips_conductor_turn() {
    let runner = CaptureScript::new(|_| maestro_fixture("loop-engage", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    let slots = take_slots(&t);
    let mission =
        "Review the current worktree, then fix and re-review until the policy bar passes.";
    let reply = send(&t, &ws, "PA", mission, "Review & fix").await;
    assert_eq!(reply, "", "no conductor turn");
    assert!(runner.with_role(AgentRole::Maestro).is_empty());
    assert!(t.store.workspace(&ws).unwrap().has_run());
    assert_eq!(t.engine.chat_loop_goal(&ws, "PA").0, mission);
    assert_eq!(t.engine.chat_tab_title(&ws, "PA"), "Review & fix");
    let items = content_items(&t.engine.workspace_chat_items(&ws, "PA").await);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].role, "user");
    assert_eq!(items[0].text, "Review & fix");

    send(&t, &ws, "PA", "where are we?", "").await;
    let specs = runner.with_role(AgentRole::Maestro);
    assert_eq!(specs.len(), 1);
    assert!(specs[0].prompt.contains("where are we?"));
    assert!(
        specs[0]
            .system_prompt
            .contains("do not do the workflow's phase work yourself"),
        "{}",
        specs[0].system_prompt
    );
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_engage_persists_image_attachments() {
    let runner = CaptureScript::new(|_| maestro_fixture("loop-img", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    let slots = take_slots(&t);
    let m = marker("img1");
    let reply = send_with(
        &t,
        &ws,
        "PA",
        &format!("look at this {m}"),
        &[png("img1", "shot.png")],
        "",
    )
    .await;
    assert_eq!(reply, "");
    let items = content_items(&t.engine.workspace_chat_items(&ws, "PA").await);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].role, "user");
    assert!(items[0].text.contains(&m), "{}", items[0].text);
    assert_eq!(items[0].attachments.len(), 1);
    assert_eq!(items[0].attachments[0].id, "img1");
    assert!(!items[0].attachments[0].url.is_empty());
    let named = t.store.workspace(&ws).unwrap();
    assert!(!named.goal.contains("⟦attachment:"), "{}", named.goal);
    assert_eq!(t.engine.chat_tab_title(&ws, "PA"), "look at this");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_engage_does_not_mark_tab_started() {
    let runner = CaptureScript::new(|_| Vec::new());
    let t = TestEngine::new(Some(runner.provider()));
    t.install_fixture_pack();
    let (ws, _repo) = scratch(&t, "scratch").await;
    t.engine
        .remember_chat_loop_policy(&ws, "PA", "no.such.loop", "")
        .await;
    let reply = send(&t, &ws, "PA", "review and fix", "Review & fix").await;
    assert!(reply.contains("I couldn't engage"), "{reply}");
    assert!(!t.engine.chat_loop_started(&ws, "PA"));
    assert_eq!(t.engine.chat_loop_goal(&ws, "PA").0, "review and fix");
    assert!(!t.store.workspace(&ws).unwrap().has_run());

    let slots = take_slots(&t);
    t.engine
        .remember_chat_loop_policy(&ws, "PA", "test.loops.converge", "test.policies.fail")
        .await;
    let reply = send(&t, &ws, "PA", "review and fix", "Review & fix").await;
    assert!(!reply.contains("I couldn't engage"), "{reply}");
    assert!(t.engine.chat_loop_started(&ws, "PA"));
    assert!(t.store.workspace(&ws).unwrap().has_run());
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_engage_stamps_owner_before_dispatch() {
    let runner = ConvergeRunner::new(&[0]);
    let t = TestEngine::new(Some(runner.provider()));
    t.install_fixture_pack();
    let (ws, _repo) = scratch(&t, "scratch").await;
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    t.engine
        .remember_chat_loop_policy(&ws, "PA2", "test.loops.converge", "test.policies.fail")
        .await;
    let reply = send(&t, &ws, "PA2", "fix the open findings", "Review & fix").await;
    assert!(!reply.contains("I couldn't engage"), "{reply}");
    wait_for(Duration::from_secs(15), "reviewer ran", || {
        runner.counts().1 > 0
    })
    .await;
    for spec in runner.state.lock().specs.iter() {
        assert_eq!(spec.chat_code, "PA2", "role {:?}", spec.role);
    }
    t.close().await;
}

#[tokio::test]
async fn specialist_sessions_keyed_by_owner() {
    let t = TestEngine::new(None);
    let (ws, _repo) = scratch(&t, "scratch").await;
    let a = t
        .engine
        .ensure_owned_agent_session(&ws, "coder", "CO", "Coder", "", "PA")
        .expect("PA CO");
    let b = t
        .engine
        .ensure_owned_agent_session(&ws, "coder", "CO", "Coder", "", "PA2")
        .expect("PA2 CO");
    assert_ne!(a.id, b.id, "two conductor tabs must not share a CO session");
    assert_eq!(
        t.store.session_for_chat_agent(&ws, "PA", "CO").unwrap().id,
        a.id
    );
    assert_eq!(
        t.store.session_for_chat_agent(&ws, "PA2", "CO").unwrap().id,
        b.id
    );
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_chat_loop_walk_does_not_restore_closed_tab() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    let (ws, _repo) = settled_owner(&t).await;
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    close_tab(&t.store, &ws, "PA2");
    assert!(t.store.agent(&ws, "PA2").is_none());
    t.engine
        .start_chat_loop_walk(&ws, "PA2", "", "", "fix it")
        .await;
    assert_ne!(t.store.workspace(&ws).unwrap().loop_chat_code, "PA2");
    assert!(t.engine.running_loop_by_chat(&ws, "PA2").is_none());
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_chat_loop_walk_close_after_unlock_immediate_dispatch() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    let (ws, _repo) = settled_owner(&t).await;
    let (store, id) = (Arc::clone(&t.store), ws.clone());
    t.engine
        .set_start_walk_hook(move || close_tab(&store, &id, PAIR_AGENT_CODE));
    t.engine
        .start_chat_loop_walk(&ws, PAIR_AGENT_CODE, "", "", "fix it")
        .await;
    assert_closed_tab_did_not_start_walk(&t, &ws);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_chat_loop_walk_close_after_unlock_queued_then_drain() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    let (ws, _repo) = settled_owner(&t).await;
    let mut slots = take_slots(&t);
    let (store, id) = (Arc::clone(&t.store), ws.clone());
    t.engine
        .set_start_walk_hook(move || close_tab(&store, &id, PAIR_AGENT_CODE));
    t.engine
        .start_chat_loop_walk(&ws, PAIR_AGENT_CODE, "", "", "fix it")
        .await;
    assert_ne!(
        t.store.workspace(&ws).unwrap().state,
        WorkspaceState::Queued,
        "closed tab must not be requeued"
    );
    if slots > 0 {
        t.engine.governor().release_loop();
        slots -= 1;
    }
    t.engine.drain_queued().await;
    assert_closed_tab_did_not_start_walk(&t, &ws);
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_chat_loop_walk_clears_stale_goal_display() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    let (ws, _repo) = settled_owner(&t).await;
    t.store.update_workspace(&ws, |w| {
        w.goal = "Linear ENG-123\n\nFull issue body".into();
        w.goal_display = "Linear ENG-123 · title".into();
    });
    let slots = take_slots(&t);
    t.engine
        .start_chat_loop_walk(&ws, PAIR_AGENT_CODE, "", "", "fix it")
        .await;
    let got = t.store.workspace(&ws).unwrap();
    assert_eq!(got.goal, "fix it");
    assert_eq!(got.goal_display, "", "a different goal drops the display");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_goal_images_use_engage_turn_not_first_chat() {
    let runner = CaptureScript::new(|_| maestro_fixture("engage-img", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    // The Agent-mode turn records imgA on PA's first user message.
    let (text, imgs) = crate::attachments::prepare_chat_attachments(
        &t.data_dir,
        &ws,
        &format!("see {}", marker("imgA")),
        &[png("imgA", "a.png")],
    )
    .unwrap();
    t.engine.ensure_pair_agent(&ws, "PA", "");
    let sess = t
        .engine
        .ensure_agent_session(&ws, "coder", "PA", "Agent", "")
        .unwrap();
    SessionMirror::new(Arc::clone(&t.store), &sess.id, "", &sess.provider)
        .record_user("", &text, "", &imgs);

    let slots = take_slots(&t);
    let reply = send_with(
        &t,
        &ws,
        "PA",
        &format!("now {}", marker("imgB")),
        &[png("imgB", "b.png")],
        "",
    )
    .await;
    assert!(!reply.contains("I couldn't engage"), "{reply}");
    let imgs = t.engine.loop_goal_images(&ws, "PA");
    assert_eq!(imgs.len(), 1, "{imgs:?}");
    assert_eq!(imgs[0].id, "imgB", "the engage turn's set");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reengage_keeps_prompt_action_goal_display() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    t.install_fixture_pack();
    let (ws, _repo) = settled_owner(&t).await;
    let slots = take_slots(&t);
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    let wire =
        "The human already wrote this change. Review the current worktree, then fix and re-review.";
    send(&t, &ws, "PA2", wire, "Review & fix").await;
    let rec = t.store.workspace(&ws).unwrap();
    assert_eq!(rec.goal, wire);
    assert_eq!(rec.goal_display, "Review & fix");
    let scoped = t.engine.chat_scoped_workspace(rec, "PA2");
    assert_eq!(Walk::new(&t.engine, &scoped).goal_label(), "Review & fix");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_identity_keeps_a_quoted_goal_decoded() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    t.install_fixture_pack();
    let (ws, _repo) = settled_owner(&t).await;
    let slots = take_slots(&t);
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    let wire = crate::view::composer::Segment::Quote("first".into()).wire();
    send(&t, &ws, "PA2", &wire, "").await;
    let rec = t.store.workspace(&ws).unwrap();
    let scoped = t.engine.chat_scoped_workspace(rec, "PA2");
    assert_eq!(scoped.goal, wire);
    t.engine.persist_scoped_identity(&scoped, true);
    assert_eq!(t.store.workspace(&ws).unwrap().goal, "> first");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_workflow_action_engages_its_goal_workflow_and_policy() {
    let t = TestEngine::new(Some(CaptureScript::new(|_| Vec::new()).provider()));
    t.install_fixture_pack();
    let mut set = t.store.settings();
    set.loop_policies = [("test.loops.verify".into(), "test.policies.fail".into())].into();
    t.store.set_settings(set);
    t.install_test_pack(
        "Canned",
        r#"
[bundle]
name = "Canned"
id = "test.canned"
version = "1.0.0"

[[prompt]]
id = "test.canned.verify"
name = "Verify it"
slash = "verify-it"
mode = "autopilot"
workflow = "test.loops.verify"
interpreter = "shebang"
body = '''
#!/bin/sh
printf '%s\n' '{"prompt":"Verify the worktree."}'
'''
"#,
    );
    let (ws, _repo) = settled_owner(&t).await;
    t.store.update_workspace(&ws, |w| {
        w.loop_id = "test.loops.converge".into();
        w.policy_id = "recur.policies.cautious".into();
    });
    let slots = take_slots(&t);
    t.engine.ensure_pair_agent(&ws, "PA2", "");
    let reply = send(&t, &ws, "PA2", "/verify-it", "").await;
    assert_eq!(reply, "");
    let rec = t.store.workspace(&ws).unwrap();
    assert_eq!(rec.goal, "Verify the worktree.");
    assert_eq!(rec.goal_display, "Verify it");
    assert_eq!(
        t.engine.chat_loop_policy(&ws, "PA2"),
        ("test.loops.verify".into(), "test.policies.fail".into()),
        "the workflow's own policy, not the last run's"
    );
    let rec = t
        .store
        .update_workspace(&ws, |w| w.policy_id = "recur.policies.cautious".into())
        .unwrap();
    let action = |loop_id| t.engine.action_policy(&rec, "PA3", loop_id);
    assert_eq!(
        action("test.loops.verify"),
        "recur.policies.cautious",
        "the same workflow keeps the workspace's pick"
    );
    assert_eq!(action("test.loops.converge"), "recur.policies.balanced");
    release_slots(&t, slots);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_engage_passes_the_full_transcript_quote_to_the_planner() {
    let runner = CaptureScript::new(|_| maestro_fixture("plan-quote", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    t.store.update_workspace(&ws, |w| w.is_main = true);
    let wire = crate::view::composer::Segment::Quote("first\n  @notes.md".into()).wire();
    send(&t, &ws, "PA", &wire, "").await;
    assert_eq!(
        t.store.workspace(&ws).unwrap().goal,
        "> first\n>   @notes.md"
    );
    wait_for(Duration::from_secs(10), "the planner turn", || {
        !runner.with_role(AgentRole::Maestro).is_empty()
    })
    .await;
    let planner = runner.with_role(AgentRole::Maestro).remove(0);
    assert_eq!(planner.prompt, "> first\n>   @notes.md");
    assert!(planner.system_prompt.contains("> first\n>   @notes.md"));
    assert_eq!(t.engine.session_chat_items(&ws, "PA").await[0].text, wire);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_goal_images_sets_planner_spec() {
    let runner = CaptureScript::new(|_| maestro_fixture("plan-img", "OK."));
    let t = TestEngine::new(Some(runner.provider()));
    let (ws, _repo) = scratch(&t, "scratch").await;
    let m = marker("img1");
    send_with(
        &t,
        &ws,
        "PA",
        &format!("look at this {m}"),
        &[png("img1", "shot.png")],
        "",
    )
    .await;
    wait_for(Duration::from_secs(10), "the planner turn", || {
        !runner.with_role(AgentRole::Maestro).is_empty()
    })
    .await;
    let planner = runner.with_role(AgentRole::Maestro).remove(0);
    assert_eq!(planner.images.len(), 1, "{:?}", planner.images);
    assert_eq!(planner.images[0].id, "img1");
    assert!(planner.prompt.contains(&m), "{}", planner.prompt);
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_recur_starts_prompt_actions_and_workflows_in_their_own_chat() {
    let runner = CaptureScript::new(|_| maestro_fixture("app-action", "Looked."));
    let t = TestEngine::new(Some(runner.provider()));
    t.engine.set_fan_out_poll(Duration::from_millis(50));
    t.install_fixture_pack();
    let act = |slash: &str, mode: &str, extra: &str, prompt: &str| {
        format!(
            "\n[[prompt]]\nid = \"t.{slash}\"\nname = \"{slash} action\"\nslash = \"{slash}\"\nmode = \"{mode}\"\n{extra}interpreter = \"shebang\"\nbody = \"#!/bin/sh\\nprintf '%s\\\\n' '{{\\\"prompt\\\":\\\"{prompt}\\\",\\\"display\\\":\\\"{slash} action\\\"}}'\\n\"\n"
        )
    };
    t.install_test_pack(
        "AppActions",
        &format!(
            "[bundle]\nname = \"AppActions\"\nid = \"t.app\"\nversion = \"1.0.0\"\n{}{}{}",
            act("peek", "review", "", "peek the worktree"),
            act(
                "wf",
                "loop",
                "loop = \"test.loops.converge\"\n",
                "wf the worktree"
            ),
            act("noop", "", "", ""),
        ),
    );
    let (ws, _repo) = scratch(&t, "scratch").await;
    let app = recur_domain::APP_AGENT_CODE;
    let msg = |text: &'static str, mode: &'static str| {
        let (e, ws) = (Arc::clone(&t.engine), ws.clone());
        async move {
            e.message_workspace_from_app(app, &ws, text, mode, &[])
                .await
        }
    };
    let saw = |needle: &'static str| {
        let runner = &runner;
        move || {
            runner
                .specs
                .lock()
                .iter()
                .any(|s| s.prompt.contains(needle))
        }
    };
    let reports = || {
        runner
            .with_role(AgentRole::Maestro)
            .iter()
            .filter(|s| s.route.code == app && s.prompt.starts_with(&format!("Workspace {ws}")))
            .count()
    };
    let settled = || t.engine.child_settled_for_chat(&ws);

    let r = msg("/nope", "").await;
    assert!(
        r.starts_with("message_workspace: no prompt action /nope. Available:")
            && r.contains("/peek (peek action, review)")
            && r.contains("/wf (wf action, loop)"),
        "{r}"
    );
    assert_eq!(
        msg("hi", "bogus").await,
        "message_workspace: unknown mode bogus"
    );
    assert_eq!(
        msg("/peek now", "").await,
        "message_workspace: /peek takes no arguments"
    );
    assert_eq!(
        msg("/peek", "agent").await,
        "message_workspace: /peek runs in review mode; omit mode to run it"
    );
    let tabs = t.engine.list_workspace_chats(&ws).len();
    assert_eq!(
        msg("/noop", "").await,
        "Ran noop action with nothing to send to the agent. noop action"
    );
    assert_eq!(
        t.engine.list_workspace_chats(&ws).len(),
        tabs,
        "a no-send action opens no chat"
    );

    let r = msg("/peek", "").await;
    assert!(
        r.starts_with("Started peek action in chat PA2 (review mode).")
            && r.contains("You get a turn here"),
        "{r}"
    );
    wait_for(
        Duration::from_secs(10),
        "review turn",
        saw("peek the worktree"),
    )
    .await;
    wait_for(Duration::from_secs(10), "action report", || reports() == 1).await;
    wait_for(Duration::from_secs(10), "review turn settles", settled).await;
    assert_eq!(t.engine.chat_mode_for(&ws, "PA2"), "review");

    let r = msg("Sketch the plan.", "plan").await;
    assert!(
        r.starts_with("Started plan turn in chat PA3 (plan mode)."),
        "{r}"
    );
    wait_for(
        Duration::from_secs(10),
        "plan turn",
        saw("Sketch the plan."),
    )
    .await;
    wait_for(Duration::from_secs(10), "plan report", || reports() == 2).await;
    wait_for(Duration::from_secs(10), "plan turn settles", settled).await;
    assert_eq!(t.engine.chat_mode_for(&ws, "PA3"), "plan");

    let r = msg("/frontend-design tidy the header", "").await;
    assert!(r.contains("started a new Agent chat turn"), "{r}");
    wait_for(
        Duration::from_secs(10),
        "a non-action slash goes to the agent",
        saw("tidy the header"),
    )
    .await;
    wait_for(Duration::from_secs(10), "plain report", || reports() == 3).await;
    wait_for(Duration::from_secs(10), "plain turn settles", settled).await;

    let mut set = t.store.settings();
    set.loop_policies = [("test.loops.converge".into(), "test.policies.fail".into())].into();
    t.store.set_settings(set);
    t.store.update_workspace(&ws, |w| {
        w.loop_id = "test.loops.verify".into();
        w.policy_id = "recur.policies.cautious".into();
    });
    let slots = take_slots(&t);
    let r = msg("/wf", "").await;
    assert!(
        r.starts_with("Started wf action in chat PA4 (loop mode)."),
        "{r}"
    );
    wait_for(Duration::from_secs(10), "workflow engaged", || {
        t.engine.chat_loop_started(&ws, "PA4")
    })
    .await;
    assert_eq!(t.engine.chat_loop_goal(&ws, "PA4").0, "wf the worktree");
    assert_eq!(t.engine.chat_tab_title(&ws, "PA4"), "wf action");
    assert_eq!(
        t.engine.chat_loop_policy(&ws, "PA4"),
        ("test.loops.converge".into(), "test.policies.fail".into())
    );
    wait_for(Duration::from_secs(10), "workflow report re-armed", || {
        t.store
            .workspace(&ws)
            .and_then(|w| w.fan_out)
            .is_some_and(|f| f.outcome != APP_REPORT_ARMED)
    })
    .await;
    let r = msg("/peek", "").await;
    assert!(r.contains("is busy"), "a running workflow refuses: {r}");
    release_slots(&t, slots);
    t.close().await;
}

/// The project's Update with base before review: a review-first engage brings
/// a clean branch up to date, leaves a dirty one alone with a note, and a
/// workflow that opens on planning never touches the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_first_engage_updates_with_base_when_opted_in() {
    let runner = CaptureScript::new(|_| Vec::new());
    let t = TestEngine::new(Some(runner.provider()));
    t.install_fixture_pack();
    let slots = take_slots(&t);
    let repo = init_repo();
    t.store
        .add_project(recur_domain::Project {
            id: "proj".into(),
            name: "proj".into(),
            repo_path: repo.path.clone(),
            base_branch: "main".into(),
            update_base_before_review: true,
            ..Default::default()
        })
        .unwrap();
    let mut ids = Vec::new();
    for name in ["clean", "dirty", "docs"] {
        ids.push(
            t.engine
                .create_workspace("proj", name, "")
                .await
                .unwrap()
                .id,
        );
    }
    std::fs::write(std::path::Path::new(&repo.path).join("landed.txt"), "x\n").unwrap();
    crate::testing::git(&repo.path, &["add", "landed.txt"]);
    crate::testing::git(&repo.path, &["commit", "-m", "land on main"]);
    let wt = |id: &str| std::path::PathBuf::from(t.store.workspace(id).unwrap().worktree_path);
    std::fs::write(wt(&ids[1]).join("wip.txt"), "wip\n").unwrap();
    let note = |id: &str| {
        t.store
            .feed(id)
            .unwrap_or_default()
            .into_iter()
            .find(|f| f.chat_code == "PA" && f.text.contains("<code>main</code>"))
            .map(|f| f.text)
            .unwrap_or_default()
    };
    for (id, lp) in [
        (&ids[0], "test.loops.converge"),
        (&ids[1], "test.loops.converge"),
        (&ids[2], "test.loops.docs"),
    ] {
        t.engine
            .remember_chat_loop_policy(id, "PA", lp, "test.policies.fail")
            .await;
        let reply = send(&t, id, "PA", "review and fix", "Review & fix").await;
        assert!(reply.is_empty(), "{reply}");
    }
    assert!(wt(&ids[0]).join("landed.txt").exists());
    assert!(
        note(&ids[0]).starts_with("Updated with latest"),
        "{}",
        note(&ids[0])
    );
    assert!(!wt(&ids[1]).join("landed.txt").exists());
    assert!(wt(&ids[1]).join("wip.txt").exists());
    assert!(
        note(&ids[1]).contains("uncommitted changes"),
        "{}",
        note(&ids[1])
    );
    assert!(!wt(&ids[2]).join("landed.txt").exists());
    assert!(note(&ids[2]).is_empty(), "{}", note(&ids[2]));
    release_slots(&t, slots);
    t.close().await;
}

/// While the base update runs, Stop or closing the tab keeps the workflow from
/// starting, and a follow-up waits for the engage instead of repeating it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_close_and_follow_ups_during_the_update_before_review() {
    for act in ["stop", "close", "follow-up"] {
        let runner = CaptureScript::new(|_| maestro_fixture("catch-up", "OK."));
        let t = TestEngine::new(Some(runner.provider()));
        t.install_fixture_pack();
        let slots = take_slots(&t);
        let repo = init_repo();
        t.store
            .add_project(recur_domain::Project {
                id: "proj".into(),
                name: "proj".into(),
                repo_path: repo.path.clone(),
                base_branch: "main".into(),
                update_base_before_review: true,
                ..Default::default()
            })
            .unwrap();
        let ws = t.engine.create_workspace("proj", "w", "").await.unwrap().id;
        t.engine.ensure_pair_agent(&ws, "PA2", "");
        t.engine
            .remember_chat_loop_policy(&ws, "PA", "test.loops.converge", "test.policies.fail")
            .await;
        let root = std::path::PathBuf::from(&repo.path);
        std::fs::write(root.join("landed.txt"), "x\n").unwrap();
        crate::testing::git(&repo.path, &["add", "landed.txt"]);
        crate::testing::git(&repo.path, &["commit", "-m", "land on main"]);
        let (hung, go) = (root.join(".git/hung"), root.join(".git/go"));
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        recur_exec::write_executable(
            root.join(".git/hooks/post-merge"),
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                hung.display(),
                go.display()
            ),
            0o755,
        )
        .unwrap();
        let spawn = |text: &'static str| {
            let (e, ws) = (Arc::clone(&t.engine), ws.clone());
            tokio::spawn(async move {
                e.send_workspace_message(&ws, "PA", text, "", None, &[], "loop", "")
                    .await
            })
        };
        let first = spawn("review and fix");
        wait_for(Duration::from_secs(10), "the update", || hung.exists()).await;
        let mut second = None;
        match act {
            "stop" => assert!(t.engine.cancel_chat(&ws, "PA").await),
            "close" => {
                t.engine.close_workspace_chat(&ws, "PA").await;
            }
            _ => {
                second = Some(spawn("also check the docs"));
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        std::fs::write(&go, "").unwrap();
        let reply = first.await.unwrap();
        let started = t.store.workspace(&ws).unwrap().has_run();
        match second {
            None => {
                assert!(!started, "{act}: the workflow started");
                assert!(!t.engine.chat_loop_started(&ws, "PA"), "{act}");
                assert_eq!(reply.is_empty(), act == "close", "{act}: {reply}");
            }
            Some(second) => {
                assert!(started && reply.is_empty(), "{reply}");
                let reply = second.await.unwrap();
                assert!(!reply.contains("couldn't engage"), "{reply}");
                assert_eq!(t.engine.chat_loop_goal(&ws, "PA").0, "review and fix");
                assert!(
                    runner
                        .with_role(AgentRole::Maestro)
                        .iter()
                        .any(|s| s.prompt.contains("also check the docs")),
                    "the follow-up reached the conductor"
                );
            }
        }
        release_slots(&t, slots);
        t.close().await;
    }
}

/// A second tab that starts its workflow while the first still updates with
/// base waits for it, then both start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_tabs_engage_during_the_update_before_review() {
    for second_loop in ["test.loops.converge", "test.loops.docs"] {
        let runner = CaptureScript::new(|_| maestro_fixture("two-tabs", "OK."));
        let t = TestEngine::new(Some(runner.provider()));
        t.install_fixture_pack();
        let slots = take_slots(&t);
        let repo = init_repo();
        t.store
            .add_project(recur_domain::Project {
                id: "proj".into(),
                name: "proj".into(),
                repo_path: repo.path.clone(),
                base_branch: "main".into(),
                update_base_before_review: true,
                ..Default::default()
            })
            .unwrap();
        let ws = t.engine.create_workspace("proj", "w", "").await.unwrap().id;
        for (code, lp) in [("PA", "test.loops.converge"), ("PA2", second_loop)] {
            t.engine.ensure_pair_agent(&ws, code, "");
            t.engine
                .remember_chat_loop_policy(&ws, code, lp, "test.policies.fail")
                .await;
        }
        let root = std::path::PathBuf::from(&repo.path);
        std::fs::write(root.join("landed.txt"), "x\n").unwrap();
        crate::testing::git(&repo.path, &["add", "landed.txt"]);
        crate::testing::git(&repo.path, &["commit", "-m", "land on main"]);
        let (hung, go) = (root.join(".git/hung"), root.join(".git/go"));
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        recur_exec::write_executable(
            root.join(".git/hooks/post-merge"),
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                hung.display(),
                go.display()
            ),
            0o755,
        )
        .unwrap();
        let spawn = |code: &'static str, text: &'static str| {
            let (e, ws) = (Arc::clone(&t.engine), ws.clone());
            tokio::spawn(async move {
                e.send_workspace_message(&ws, code, text, "", None, &[], "loop", "")
                    .await
            })
        };
        let first = spawn("PA", "review and fix");
        wait_for(Duration::from_secs(10), "the update", || hung.exists()).await;
        let mut second = spawn("PA2", "the second goal");
        let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
        assert!(early.is_err(), "{second_loop}: the second tab waited");
        assert!(!t.store.workspace(&ws).unwrap().has_run(), "{second_loop}");
        std::fs::write(&go, "").unwrap();
        for (code, reply) in [("PA", first.await), ("PA2", second.await)] {
            let reply = reply.unwrap();
            assert!(reply.is_empty(), "{second_loop} {code}: {reply}");
            assert!(
                t.engine.chat_loop_started(&ws, code),
                "{second_loop} {code}"
            );
        }
        assert_eq!(t.engine.chat_loop_goal(&ws, "PA").0, "review and fix");
        assert_eq!(t.engine.chat_loop_goal(&ws, "PA2").0, "the second goal");
        release_slots(&t, slots);
        t.close().await;
    }
}
