use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use recur_agent_tools::PermissionAsk;
use recur_domain::{PermissionDecision, PermissionRequest};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::loop_handle::{LoopHandle, LoopState};
use crate::loop_registry::RunningLoop;
use crate::testing::TestEngine;

type Outcome = Result<PermissionDecision, recur_agent::PermissionAbandoned>;

fn req(tool: &str) -> PermissionRequest {
    PermissionRequest {
        workspace_id: "W1".into(),
        agent_code: "C".into(),
        tool: tool.into(),
        ..PermissionRequest::default()
    }
}

fn ask(
    b: &Arc<PermissionBroker>,
    cancel: &CancellationToken,
    r: PermissionRequest,
) -> tokio::task::JoinHandle<Outcome> {
    let b = Arc::clone(b);
    let cancel = cancel.clone();
    tokio::spawn(async move { b.request(&cancel, r, None).await })
}

async fn wait_for_pending(b: &PermissionBroker) -> PermissionRequest {
    for _ in 0..2000 {
        if let Some(p) = b.pending().into_iter().next() {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("no permission request became pending");
}

#[tokio::test]
async fn blocks_until_answered() {
    let b = Arc::new(PermissionBroker::new());
    let notified: Arc<Mutex<Vec<PermissionRequest>>> = Arc::default();
    let n = Arc::clone(&notified);
    b.set_notify(move |r| n.lock().push(r.clone()));
    let out = ask(&b, &CancellationToken::new(), req("Bash"));
    let r = wait_for_pending(&b).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !out.is_finished(),
        "request returned before it was answered"
    );
    assert!(b.answer(
        &r.id,
        PermissionDecision {
            allow: true,
            ..Default::default()
        }
    ));
    let got = out.await.unwrap().unwrap();
    assert!(got.allow);
    let n = notified.lock();
    assert_eq!(n.len(), 1);
    assert_eq!(n[0].tool, "Bash");
}

#[tokio::test]
async fn answer_is_idempotent() {
    let b = Arc::new(PermissionBroker::new());
    let out = ask(&b, &CancellationToken::new(), req("Bash"));
    let r = wait_for_pending(&b).await;
    assert!(b.answer(
        &r.id,
        PermissionDecision {
            allow: true,
            ..Default::default()
        }
    ));
    out.await.unwrap().unwrap();
    assert!(!b.answer(&r.id, PermissionDecision::default()));
    assert!(!b.answer("perm-nope", PermissionDecision::default()));
}

#[tokio::test]
async fn times_out_as_denial() {
    let b = PermissionBroker::new();
    let d = b
        .request(
            &CancellationToken::new(),
            req("Bash"),
            Some(Duration::from_millis(10)),
        )
        .await
        .expect("timeout is a verdict");
    assert!(!d.allow);
    assert!(d.reason.contains("no answer"), "{}", d.reason);
    assert_eq!(d.reason, "no answer within 10ms: denied automatically");
    assert!(b.pending().is_empty());
}

fn asked(tool: &str, input: &str) -> PermissionAsk {
    PermissionAsk {
        tool: tool.into(),
        input: input.into(),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn waits_past_ten_minutes_and_the_setting_restores_a_timeout() {
    let te = TestEngine::new(None);
    let start = |eng: &Arc<Engine>| {
        let eng = Arc::clone(eng);
        tokio::spawn(async move {
            eng.request_permission(
                &CancellationToken::new(),
                "W",
                "PA",
                asked("Bash", r#"{"command":"ls"}"#),
            )
            .await
        })
    };
    let waiting = start(&te.engine);
    let r = wait_for_pending(te.engine.permission_broker()).await;
    tokio::time::sleep(Duration::from_secs(48 * 3600)).await;
    assert!(!waiting.is_finished(), "denied while the human was away");
    let allow = PermissionDecision {
        allow: true,
        ..Default::default()
    };
    assert!(te.engine.answer_permission(&r.id, allow.clone()));
    assert!(waiting.await.unwrap().unwrap().allow);
    assert!(!te.engine.answer_permission(&r.id, allow), "a late answer");
    assert_eq!(te.events.by_name("permission.resolved").len(), 1);

    let mut set = te.store.settings();
    set.permission_timeout_minutes = 30;
    te.store.set_settings(set);
    let began = tokio::time::Instant::now();
    let v = start(&te.engine).await.unwrap().unwrap();
    assert!(!v.allow);
    assert_eq!(v.reason, "no answer within 30m0s: denied automatically");
    assert_eq!(began.elapsed().as_secs(), 30 * 60);
    te.close().await;
}

#[tokio::test]
async fn a_dropped_call_leaves_the_queue() {
    let b = Arc::new(PermissionBroker::new());
    let resolved: Arc<Mutex<Vec<String>>> = Arc::default();
    let r2 = Arc::clone(&resolved);
    b.set_resolved(move |id, _| r2.lock().push(id.to_owned()));
    let out = ask(&b, &CancellationToken::new(), req("Bash"));
    let r = wait_for_pending(&b).await;
    out.abort();
    let _ = out.await;
    assert!(b.pending().is_empty(), "a prompt nobody can answer");
    assert_eq!(*resolved.lock(), vec![r.id]);
}

#[tokio::test(start_paused = true)]
async fn turn_deadlines_stand_still_while_the_human_decides() {
    let te = TestEngine::new(None);
    te.store
        .add_workspace(recur_domain::Workspace {
            id: "W".into(),
            ..Default::default()
        })
        .unwrap();
    let turn = te
        .engine
        .register_chat_turn("W", "PA", CancellationToken::new())
        .unwrap();
    turn.arm(Duration::from_secs(120));
    let scope = {
        let eng = Arc::clone(&te.engine);
        tokio::spawn(async move {
            eng.permission_broker()
                .sleep_unless_waiting("W", Duration::from_secs(60))
                .await
        })
    };
    tokio::time::sleep(Duration::from_secs(50)).await;
    let eng = Arc::clone(&te.engine);
    let waiting = tokio::spawn(async move {
        eng.request_permission(
            &CancellationToken::new(),
            "W",
            "PA",
            asked("Bash", r#"{"command":"ls"}"#),
        )
        .await
    });
    let r = wait_for_pending(te.engine.permission_broker()).await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(!turn.is_timed_out() && !scope.is_finished());
    te.engine
        .answer_permission(&r.id, PermissionDecision::default());
    waiting.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!scope.is_finished(), "the wait was counted");
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(scope.is_finished());
    assert!(!turn.is_timed_out());
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(turn.is_timed_out(), "the deadline starts over");
    te.close().await;
}

#[tokio::test]
async fn releases_on_dead_agent() {
    let b = Arc::new(PermissionBroker::new());
    let resolved: Arc<Mutex<Vec<String>>> = Arc::default();
    let r2 = Arc::clone(&resolved);
    b.set_resolved(move |id, _| r2.lock().push(id.to_owned()));
    let cancel = CancellationToken::new();
    let out = ask(&b, &cancel, req("Bash"));
    let r = wait_for_pending(&b).await;
    cancel.cancel();
    assert!(out.await.unwrap().is_err(), "abandonment");
    assert!(b.pending().is_empty());
    assert_eq!(*resolved.lock(), vec![r.id]);
}

#[tokio::test]
async fn end_turn_releases_waiters() {
    let b = Arc::new(PermissionBroker::new());
    let out = ask(&b, &CancellationToken::new(), req("Bash"));
    wait_for_pending(&b).await;
    b.end_turn("W1", "C");
    let got = out.await.unwrap().unwrap();
    assert!(!got.allow);
    assert_eq!(got.reason, "the turn ended before this was answered");
    assert!(b.pending().is_empty());
}

#[tokio::test]
async fn remembers_for_the_turn() {
    let b = Arc::new(PermissionBroker::new());
    let out = ask(&b, &CancellationToken::new(), req("Bash"));
    let r = wait_for_pending(&b).await;
    b.answer(
        &r.id,
        PermissionDecision {
            allow: true,
            remember: true,
            ..Default::default()
        },
    );
    out.await.unwrap().unwrap();

    let d = b
        .request(&CancellationToken::new(), req("Bash"), None)
        .await
        .unwrap();
    assert!(d.allow, "remembered tool auto-allows");

    let other = ask(&b, &CancellationToken::new(), req("Write"));
    let got = wait_for_pending(&b).await;
    assert_eq!(got.tool, "Write");
    b.answer(
        &got.id,
        PermissionDecision {
            allow: true,
            ..Default::default()
        },
    );
    other.await.unwrap().unwrap();

    b.end_turn("W1", "C");
    let next = ask(&b, &CancellationToken::new(), req("Bash"));
    assert_eq!(wait_for_pending(&b).await.tool, "Bash");
    b.end_turn("W1", "C");
    next.await.unwrap().unwrap();
}

#[tokio::test]
async fn surface_for() {
    let te = TestEngine::new(None);
    let e = &te.engine;
    te.store
        .add_workspace(recur_domain::Workspace {
            id: "W".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(e.permission_surface_for("W", "PA"), PERMISSION_SURFACE_CHAT);
    let h = LoopHandle::new("W", "proj", "W", LoopState::default());
    assert!(e.register_loop(RunningLoop {
        handle: h,
        cancel: CancellationToken::new(),
    }));
    assert_eq!(e.permission_surface_for("W", "CD"), PERMISSION_SURFACE_LOOP);
    e.register_chat_turn("W", "PA", CancellationToken::new())
        .unwrap();
    assert_eq!(e.permission_surface_for("W", "PA"), PERMISSION_SURFACE_CHAT);
    e.register_chat_turn("W", "MA", CancellationToken::new())
        .unwrap();
    assert_eq!(e.permission_surface_for("W", "MA"), PERMISSION_SURFACE_CHAT);
    te.close().await;
}

#[tokio::test]
async fn loop_request_raises_inbox_and_resolve_clears_it() {
    let te = TestEngine::new(None);
    let e = Arc::clone(&te.engine);
    te.store
        .add_workspace(recur_domain::Workspace {
            id: "W".into(),
            ..Default::default()
        })
        .unwrap();
    let h = LoopHandle::new("W", "proj", "W", LoopState::default());
    e.register_loop(RunningLoop {
        handle: h,
        cancel: CancellationToken::new(),
    });
    let cancel = CancellationToken::new();
    let eng = Arc::clone(&e);
    let task = tokio::spawn(async move {
        eng.request_permission(
            &cancel,
            "W",
            "CO",
            recur_agent_tools::PermissionAsk {
                tool: "Bash".into(),
                input: r#"{"command":"ls"}"#.into(),
                tool_use_id: String::new(),
            },
        )
        .await
    });
    let r = wait_for_pending(e.permission_broker()).await;
    assert_eq!(r.surface, PERMISSION_SURFACE_LOOP);
    assert_eq!(r.summary, "Bash: ls");
    let inbox = te.store.inbox().unwrap_or_default();
    let row = inbox.iter().find(|i| i.id == r.id).expect("inbox row");
    assert_eq!(row.title, "Permission needed: <b>Bash</b>");
    assert_eq!(row.target, "workspace:W");
    assert!(te.events.has("notify"));
    assert!(e.answer_permission(
        &r.id,
        PermissionDecision {
            allow: true,
            ..Default::default()
        }
    ));
    let v = task.await.unwrap().unwrap();
    assert!(v.allow);
    assert!(
        te.store
            .inbox()
            .unwrap_or_default()
            .iter()
            .all(|i| i.id != r.id)
    );
    let resolved = te.events.by_name("permission.resolved");
    assert_eq!(
        resolved[0].payload_json(),
        format!(r#"{{"allow":true,"id":"{}","reason":""}}"#, r.id)
    );
    te.close().await;
}
