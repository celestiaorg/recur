//! The phone page over fake services, driven by `scripts/check-phone.mjs`: JSON commands on
//! stdin, one JSON answer each on stdout. Nothing here reads or writes outside a temp dir.
//! `RECUR_RELAY=n0` also serves the website's page through n0's relays, and says the NodeId.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use recur_domain::{
    Agent, BriefingCounts, BriefingSnapshot, ChatImageRef, ChatItem, Commit, DiffLine, DiffStat,
    EscalationOption, FeedItem, FileDiff, FileDiffResult, Finding, InboxItem, PermissionRequest,
    Plan, PlanStep, PrReviewer, SessionView, UserQuestion, Workspace, WorkspaceBrief,
    WorkspaceChatTab,
};
use recur_remote::{DeviceKind, Devices, Limits, Options, PassThrough, Relay, Server};
use recur_services::api::{
    Asset, AssetError, ProviderQuota, Snapshot, Window, WorkspaceChatSelection,
};
use recur_services::fake::{Answer, Fake, Overrides, Seed};
use recur_services::machines::MachineState;
use recur_services::{AppEvent, Error, Services};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};

const RUNNING: &str = "LOOP-2231";
const NEEDS: &str = "LOOP-2218";

type Chat = (String, String);

#[derive(Default)]
struct State {
    items: HashMap<Chat, Vec<ChatItem>>,
    /// Engine facts and specialist sessions, by workspace.
    facts: HashMap<String, Vec<FeedItem>>,
    sessions: HashMap<String, Vec<SessionView>>,
    busy: HashSet<Chat>,
    permissions: Vec<PermissionRequest>,
    questions: Vec<UserQuestion>,
    /// Calls that reached the services, by name.
    calls: BTreeMap<String, Vec<Value>>,
    /// Holds a send's streaming until `release`.
    held: bool,
    /// The stream sequence, which goes on across turns.
    seq: i64,
    /// What `diff_vs_base` answers.
    files: Vec<FileDiff>,
    findings: Vec<Finding>,
    unseen: HashSet<Chat>,
    /// Chats a phone opened.
    chats: Vec<Chat>,
    /// Chats ever opened, so a closed chat's code is never handed out again.
    next_chat: usize,
    /// Pasted images by URL: their type and base64 bytes.
    images: HashMap<String, (String, String)>,
}

type Shared = Arc<Mutex<State>>;

fn event(name: &str, data: Value) -> AppEvent {
    AppEvent::from_wire(name, data).expect(name)
}

fn text(role: &str, text: &str) -> ChatItem {
    ChatItem {
        role: role.into(),
        kind: "text".into(),
        text: text.into(),
        ..Default::default()
    }
}

fn tool(id: &str, tool: &str, label: &str, input: Value, result: &str) -> ChatItem {
    ChatItem {
        role: "assistant".into(),
        kind: "tool".into(),
        tool: tool.into(),
        tool_id: id.into(),
        description: label.into(),
        input: input.to_string(),
        result: result.into(),
        ..Default::default()
    }
}

fn turn(id: &str, files: bool) -> ChatItem {
    ChatItem {
        role: "assistant".into(),
        kind: "turn".into(),
        duration_ms: 42_000,
        message_id: id.into(),
        checkpoint: files,
        input_tokens: 2_400,
        cache_read_tokens: 141_000,
        context_window: 200_000,
        ..Default::default()
    }
}

fn transcript(now: i64) -> Vec<ChatItem> {
    let at = |ago: i64, i: ChatItem| ChatItem {
        ts: now - ago * 1000,
        ..i
    };
    vec![
        at(
            600,
            text(
                "user",
                "Keep sign-in from hanging when the session provider stalls.",
            ),
        ),
        ChatItem {
            role: "assistant".into(),
            kind: "thinking".into(),
            text: "The refresh call has no deadline, so a stalled provider holds the request."
                .into(),
            ..Default::default()
        },
        text(
            "assistant",
            "I'll look at how the session is refreshed first.",
        ),
        tool(
            "t1",
            "Grep",
            "",
            json!({ "pattern": "refreshSession", "path": "/mock/wt/src" }),
            "src/main.go:8:func refreshSession(ctx context.Context, token string) error {",
        ),
        tool(
            "t2",
            "Read",
            "",
            json!({ "file_path": "/mock/wt/src/main.go" }),
            "package main\n\nimport (\n\t\"context\"\n\t\"net/http\"\n)\n",
        ),
        tool(
            "t3",
            "Edit",
            "",
            json!({
                "file_path": "/mock/wt/src/main.go",
                "old_string": "\treq, _ := http.NewRequest(\"POST\", sessionURL, nil)\n\treq.Header.Set(\"Authorization\", \"Bearer \"+token)",
                "new_string": "\tctx, cancel := context.WithTimeout(ctx, refreshTimeout)\n\tdefer cancel()\n\n\treq, err := http.NewRequestWithContext(ctx, \"POST\", sessionURL, nil)\n\tif err != nil {\n\t\treturn fmt.Errorf(\"build refresh request: %w\", err)\n\t}\n\treq.Header.Set(\"Authorization\", \"Bearer \"+token)",
            }),
            "ok",
        ),
        tool(
            "t4",
            "Write",
            "",
            json!({ "file_path": "/mock/wt/src/session_test.go", "content": "package main\n\nimport \"testing\"\n\nfunc TestStalledProvider(t *testing.T) {\n\tt.Parallel()\n}\n" }),
            "ok",
        ),
        ChatItem {
            result_error: true,
            ..tool(
                "t5",
                "Bash",
                "Run the session tests",
                json!({ "command": "go test ./src -run Session -count=1 -race" }),
                "--- FAIL: TestStalledProvider (8.01s)\n    session_test.go:14: deadline not set\nFAIL\nFAIL\tacme/storefront/src\t8.412s",
            )
        },
        tool(
            "t6",
            "Bash",
            "Run the session tests again",
            json!({ "command": "go test ./src -run Session" }),
            "ok  \tacme/storefront/src\t0.412s",
        ),
        tool(
            "t7",
            "mcp__recur__update_todos",
            "",
            json!({ "items": [] }),
            "Steps:\nS1 [done] Bound the refresh\nS2 [doing] Cover the failure paths\nS3 [todo] Document the timeout",
        ),
        ChatItem {
            role: "assistant".into(),
            kind: "compact".into(),
            text: "The session refresh gets a deadline.".into(),
            tokens: 182_000,
            ..Default::default()
        },
        text(
            "assistant",
            "Session refresh now has an **eight-second timeout** and explicit error handling:\n\n- `refreshSession` takes a context with a deadline\n- a timeout returns `ErrSessionStalled`, not a hang\n\n```go\nctx, cancel := context.WithTimeout(ctx, refreshTimeout)\ndefer cancel()\n\nreq, err := http.NewRequestWithContext(ctx, http.MethodPost, sessionURL, nil)\n```\n\n| Case | Before | After |\n|---|---|---|\n| Provider stalls | hangs | error in 8s |\n\nSee [the context docs](https://pkg.go.dev/context).",
        ),
        turn("m1", true),
        at(300, text("user", "Review it before I open the PR.")),
        tool(
            "t8",
            "Read",
            "",
            json!({ "file_path": "/mock/wt/src/main.go" }),
            "package main",
        ),
        tool(
            "t9",
            "mcp__recur__report_finding",
            "",
            json!({ "severity": "medium", "file": "src/session.go", "line": 37, "end_line": 41, "message": "The limiter trusts X-Forwarded-For. A client can rotate the header and skip the limit." }),
            "{}",
        ),
        tool(
            "t10",
            "mcp__recur__report_finding",
            "",
            json!({ "severity": "low", "file": "src/session.go", "line": 21, "message": "attempts keeps an entry for every key it has seen. Drop keys whose window is empty." }),
            "{}",
        ),
        ChatItem {
            children: vec![
                tool(
                    "t11a",
                    "Grep",
                    "",
                    json!({ "pattern": "clientKey" }),
                    "src/session.go:12",
                ),
                tool(
                    "t11b",
                    "Read",
                    "",
                    json!({ "file_path": "/mock/wt/src/session.go" }),
                    "package main",
                ),
            ],
            ..tool(
                "t11",
                "Agent",
                "",
                json!({ "subagent_type": "Explore", "model": "haiku", "prompt": "Find every caller of clientKey." }),
                "Two callers, both in src/session.go.",
            )
        },
        tool(
            "t12",
            "mcp__recur__run_background",
            "Start the preview server",
            json!({ "command": "pnpm dev", "title": "preview" }),
            "Started background process term-1 (preview).",
        ),
        tool(
            "t13",
            "mcp__recur__schedule_wakeup",
            "",
            json!({ "reason": "check the preview build", "delay_seconds": 3600 }),
            &format!(
                "Wakeup scheduled (in 1h, due {})",
                chrono::DateTime::from_timestamp_millis(now + 3_600_000)
                    .unwrap_or_default()
                    .to_rfc3339()
            ),
        ),
        text(
            "assistant",
            "The timeout is sound and the test covers the stall. Two findings, neither blocks the PR:\n\n1. `clientKey` trusts a header the client controls\n2. `attempts` is never pruned",
        ),
        turn("m2", true),
    ]
}

/// A long chat as it really looks: prose, code, tools, failures.
fn long_chat(turns: usize) -> Vec<ChatItem> {
    let mut out = Vec::new();
    for n in 0..turns {
        out.push(text("user", &format!("Question {n}")));
        if n % 3 == 0 {
            out.push(tool(
                &format!("l{n}a"),
                "Read",
                "",
                json!({ "file_path": format!("/mock/wt/src/file{n}.rs") }),
                "fn main() {}",
            ));
            out.push(ChatItem {
                result_error: n % 9 == 0,
                ..tool(
                    &format!("l{n}b"),
                    "Bash",
                    "Run the tests",
                    json!({ "command": "cargo test" }),
                    "ok",
                )
            });
        }
        let code = if n % 5 == 0 {
            format!(
                "\n\n```rust\n{}```",
                "    let value = compute_something_quite_long(argument_one, argument_two);\n"
                    .repeat(14)
            )
        } else {
            String::new()
        };
        out.push(text(
            "assistant",
            &format!("Answer **{n}**, in a paragraph long enough to wrap on a phone, with `code` in it and a second sentence that says why.{code}"),
        ));
        out.push(turn(&format!("long-{n}"), n % 4 == 0));
    }
    out
}

fn dl(t: &str, old: usize, new: usize, code: &str) -> DiffLine {
    let no = |n: usize| if n == 0 { String::new() } else { n.to_string() };
    DiffLine {
        old: no(old),
        new: no(new),
        r#type: t.into(),
        code_html: code
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
        ..Default::default()
    }
}

fn file(path: &str, status: &str, lines: Vec<DiffLine>) -> FileDiff {
    let n = |t: &str| lines.iter().filter(|l| l.r#type == t).count() as i64;
    FileDiff {
        path: path.into(),
        status: status.into(),
        diff: DiffStat {
            add: n("add"),
            del: n("del"),
        },
        lines: Some(lines),
        ..Default::default()
    }
}

fn changed_files() -> Vec<FileDiff> {
    let mut big = vec![dl("hunk", 0, 0, "@@ -1,12 +1,810 @@ impl Session")];
    for n in 1..=800 {
        big.push(match n % 7 {
            0 => dl("del", n, 0, &format!("    let before_{n} = session.refresh().await;")),
            1 | 2 => dl("add", 0, n, &format!("    let after_{n} = tokio::time::timeout(REFRESH_TIMEOUT, session.refresh(&token)).await.map_err(|_| Error::Stalled {{ attempt: {n} }})?;")),
            _ => dl("ctx", n, n, &format!("    // line {n} stays as it is")),
        });
    }
    let mut files = vec![
        file(
            "src/config.go",
            "m",
            vec![
                dl("hunk", 0, 0, "@@ -1,3 +1,8 @@"),
                dl("ctx", 1, 1, "package main"),
                dl("ctx", 2, 2, ""),
                dl(
                    "del",
                    3,
                    0,
                    "const sessionURL = \"https://api.example.com/session\"",
                ),
                dl("add", 0, 3, "import \"time\""),
                dl("add", 0, 4, ""),
                dl("add", 0, 5, "const ("),
                dl(
                    "add",
                    0,
                    6,
                    "\tsessionURL     = \"https://api.example.com/session\"",
                ),
                dl("add", 0, 7, "\trefreshTimeout = 8 * time.Second"),
                dl("add", 0, 8, ")"),
            ],
        ),
        file(
            "src/main.go",
            "m",
            vec![
                dl("hunk", 0, 0, "@@ -8,9 +8,14 @@ func refreshSession"),
                dl(
                    "ctx",
                    8,
                    8,
                    "func refreshSession(ctx context.Context, token string) error {",
                ),
                dl(
                    "del",
                    9,
                    0,
                    "\treq, _ := http.NewRequest(\"POST\", sessionURL, nil)",
                ),
                dl(
                    "add",
                    0,
                    9,
                    "\tctx, cancel := context.WithTimeout(ctx, refreshTimeout)",
                ),
                dl("add", 0, 10, "\tdefer cancel()"),
                dl("add", 0, 11, ""),
                dl(
                    "add",
                    0,
                    12,
                    "\treq, err := http.NewRequestWithContext(ctx, \"POST\", sessionURL, nil)",
                ),
                dl("add", 0, 13, "\tif err != nil {"),
                dl(
                    "add",
                    0,
                    14,
                    "\t\treturn fmt.Errorf(\"build refresh request: %w\", err)",
                ),
                dl("add", 0, 15, "\t}"),
                dl(
                    "ctx",
                    10,
                    16,
                    "\treq.Header.Set(\"Authorization\", \"Bearer \"+token)",
                ),
                dl("hunk", 0, 0, "@@ -22,4 +28,6 @@"),
                dl("ctx", 22, 28, "\tdefer res.Body.Close()"),
                dl("add", 0, 29, "\tif res.StatusCode != http.StatusOK {"),
                dl(
                    "add",
                    0,
                    30,
                    "\t\treturn fmt.Errorf(\"refresh failed: %s\", res.Status)",
                ),
                dl("add", 0, 31, "\t}"),
                dl("ctx", 23, 32, "\treturn nil"),
            ],
        ),
        file(
            "packages/session/src/providers/stalled_provider_integration.rs",
            "a",
            big,
        ),
        file("docs/session.md", "r", vec![]),
    ];
    files[3].old_path = "docs/sessions.md".into();
    files.push(FileDiff {
        path: "assets/flow.png".into(),
        status: "a".into(),
        ..Default::default()
    });
    files
}

fn briefing(seed: &Seed, st: &State) -> BriefingSnapshot {
    let workspaces = seed
        .workspaces
        .iter()
        .filter(|w| !w.archived)
        .filter_map(|w| {
            let mut reasons: Vec<&str> = Vec::new();
            let mut now = w.last.clone();
            if let Some(p) = st.permissions.iter().find(|p| p.workspace_id == w.id) {
                reasons.push("permission");
                now = format!("{} wants to run: {}", p.tool, p.summary);
            }
            if let Some(q) = st.questions.iter().find(|q| q.workspace_id == w.id) {
                reasons.push("question");
                now = q.question.replace("**", "");
            }
            if w.state.as_str() == "escalated"
                && seed
                    .escalations
                    .get(&w.id)
                    .is_some_and(|e| e.status == "open")
            {
                reasons.push("escalation");
                now = "Run is paused on a decision".into();
            }
            if w.plan.as_ref().is_some_and(|p| p.awaits_approval()) {
                reasons.push("plan_approval");
                now = "Plan is ready but not approved".into();
            }
            if w.retryable {
                reasons.push("retryable_failure");
                now = w.last_error.clone();
            }
            let busy = st.busy.iter().any(|(id, _)| *id == w.id);
            let bucket = if !reasons.is_empty() {
                "needs"
            } else if w.group.as_str() == "active" || busy {
                reasons.push("active_agent");
                "working"
            } else if w.group.as_str() == "ready" {
                reasons.push(if w.id == "LOOP-2224" {
                    "findings"
                } else {
                    "unseen_chat"
                });
                "pickup"
            } else {
                return None;
            };
            Some(WorkspaceBrief {
                workspace_id: w.id.clone(),
                bucket: bucket.into(),
                title: w.short.clone(),
                branch: w.branch.clone(),
                project_id: w.project_id.clone(),
                diff_add: w.diff.add,
                diff_del: w.diff.del,
                active_agents: i64::from(busy || w.group.as_str() == "active"),
                reasons: Some(reasons.into_iter().map(String::from).collect()),
                now,
                last_activity_at: w.last_activity_at,
                latest_chat_code: "PA".into(),
                changed_since_viewed: bucket == "pickup" || w.id == "LOOP-2229",
                ..Default::default()
            })
        })
        .collect();
    BriefingSnapshot {
        counts: BriefingCounts::default(),
        workspaces: Some(workspaces),
        ..Default::default()
    }
}

fn agents(st: &State, ws: &str) -> Vec<Agent> {
    st.busy
        .iter()
        .filter(|(id, _)| id == ws)
        .map(|(_, code)| Agent {
            code: code.clone(),
            workspace_id: ws.into(),
            status: "working".into(),
            ..Default::default()
        })
        .collect()
}

fn set_busy(st: &Shared, services: &Services, chat: &Chat, busy: bool) {
    if busy {
        st.lock().busy.insert(chat.clone());
    } else {
        st.lock().busy.remove(chat);
    }
    services.emit(event(
        "agent.updated",
        json!({
            "workspaceId": chat.0,
            "agentId": format!("{}-{}", chat.0, chat.1),
            "status": if busy { "working" } else { "idle" },
        }),
    ));
}

/// A turn as the engine streams one: the user row, a tool step, text, the turn end.
async fn run_turn(
    st: Shared,
    services: Services,
    chat: Chat,
    message: String,
    attachments: Vec<ChatImageRef>,
) {
    let pause = || tokio::time::sleep(Duration::from_millis(60));
    let tag = |extra: Value| {
        let mut v = json!({ "workspaceId": chat.0, "code": chat.1 });
        for (k, x) in extra.as_object().expect("object") {
            v[k] = x.clone();
        }
        v
    };
    let push = |i: ChatItem| st.lock().items.entry(chat.clone()).or_default().push(i);
    push(ChatItem {
        attachments,
        ..text("user", &message)
    });
    services.emit(event("session.user", tag(json!({ "text": message }))));
    set_busy(&st, &services, &chat, true);
    pause().await;
    push(tool(
        "s1",
        "Bash",
        "Check the working tree",
        json!({ "command": "git status" }),
        "clean",
    ));
    services.emit(event(
        "session.step",
        tag(json!({ "id": "s1", "tool": "Bash" })),
    ));
    let reply =
        "The working tree is **clean**, and the session tests pass. Nothing else to change.";
    let mut shown = String::new();
    let next_seq = || {
        let mut st = st.lock();
        st.seq += 1;
        st.seq
    };
    for word in reply.split_inclusive(' ') {
        shown.push_str(word);
        services.emit(event(
            "session.delta",
            tag(json!({ "text": shown, "seq": next_seq(), "replace": true })),
        ));
        pause().await;
        while st.lock().held {
            pause().await;
        }
    }
    push(text("assistant", reply));
    services.emit(event(
        "session.delta",
        tag(json!({ "text": reply, "seq": next_seq(), "replace": true, "done": true })),
    ));
    push(turn(&format!("m-{}", next_seq()), false));
    services.emit(event(
        "session.turn_end",
        tag(json!({ "durationMs": 1500 })),
    ));
    set_busy(&st, &services, &chat, false);
}

/// A workspace's chats, as `list_workspace_chats` answers.
fn chat_tabs(st: &State, ws: &str) -> Vec<WorkspaceChatTab> {
    let tab = |code: &str, title: &str, mode: &str| WorkspaceChatTab {
        code: code.into(),
        title: title.into(),
        mode: mode.into(),
        unseen: st.unseen.contains(&(ws.to_owned(), code.to_owned())),
        loop_started: code == "MA",
        ..Default::default()
    };
    let mut tabs = if ws == RUNNING {
        vec![
            tab("MA", "", "loop"),
            tab("PA", "Session refresh", "agent"),
            tab("PA2", "Review", "review"),
            tab("PA3", "Plan the rollout to every region", "plan"),
        ]
    } else {
        vec![tab("PA", "New chat", "agent")]
    };
    tabs.extend(
        st.chats
            .iter()
            .filter(|(of, _)| of == ws)
            .map(|(_, code)| tab(code, "", "agent")),
    );
    tabs
}

fn overrides(
    st: &Shared,
    services: &Arc<std::sync::OnceLock<Services>>,
    fake: &Arc<std::sync::OnceLock<Arc<Fake>>>,
) -> Overrides {
    let log = {
        let st = Arc::clone(st);
        move |name: &str, v: Value| {
            st.lock().calls.entry(name.into()).or_default().push(v);
        }
    };
    let at = |st: &Shared| Arc::clone(st);
    let (a, b, c, d, e, f, g) = (at(st), at(st), at(st), at(st), at(st), at(st), at(st));
    let (svc_a, svc_b, svc_c) = (services.clone(), services.clone(), services.clone());
    let (log_a, log_b, log_c, log_d, log_e) = (
        log.clone(),
        log.clone(),
        log.clone(),
        log.clone(),
        log.clone(),
    );
    let pasted = at(st);
    Overrides::default()
        .fetch_asset(move |_, url| {
            use base64::Engine as _;
            let (mime, data) = pasted
                .lock()
                .images
                .get(&url)
                .cloned()
                .ok_or_else(AssetError::not_found)?;
            Ok(Asset {
                content_type: mime,
                body: base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap_or_default(),
                ..Default::default()
            })
        })
        .get_briefing(move |seed, ()| Ok(briefing(seed, &a.lock())))
        .list_loop_agents(move |_, ws| Ok(agents(&b.lock(), &ws)))
        .list_pending_permissions(move |_, ()| Ok(c.lock().permissions.clone()))
        .list_pending_questions(move |_, ()| Ok(d.lock().questions.clone()))
        .answer_permission(move |_, (id, allow, reason, remember)| {
            log_a("answer_permission", json!({ "id": id, "allow": allow, "reason": reason, "remember": remember }));
            let mut st = e.lock();
            let before = st.permissions.len();
            st.permissions.retain(|p| p.id != id);
            if st.permissions.len() == before {
                return Err(Error::new("this request is no longer waiting"));
            }
            svc_a.get().expect("services").emit(event(
                "permission.resolved",
                json!({ "id": id, "allow": allow, "reason": reason }),
            ));
            Ok(())
        })
        .answer_question(move |_, (id, choice, free_text, _)| {
            log_b("answer_question", json!({ "id": id, "choice": choice, "free": free_text }));
            f.lock().questions.retain(|q| q.id != id);
            svc_b.get().expect("services").emit(event(
                "question.answered",
                json!({ "id": id, "answer": { "choice": choice, "freeText": free_text } }),
            ));
            Ok(())
        })
        .answer_escalation(move |seed, (ws, choice, free_text, _)| {
            log_c("answer_escalation", json!({ "ws": ws, "choice": choice, "free": free_text }));
            let e = seed.escalations.get_mut(&ws).ok_or_else(|| Error::new("gone"))?;
            e.status = "answered".into();
            Ok(e.clone())
        })
        .approve_plan(move |seed, ws| {
            log_d("approve_plan", json!({ "ws": ws }));
            if let Some(p) = seed.workspace_mut(&ws).and_then(|w| w.plan.as_mut()) {
                p.approved = true;
            }
            Ok("Plan approved".to_owned())
        })
        .workspace_chat_items(move |_, (ws, code)| {
            Ok(g.lock().items.get(&(ws, code)).cloned().unwrap_or_default())
        })
        .list_terminals(|_, ws| {
            Ok((ws == RUNNING)
                .then(|| recur_services::api::TermInfo {
                    id: "term-1".into(),
                    workspace_id: ws,
                    title: "preview".into(),
                    background: true,
                    started_by: "PA".into(),
                    ..Default::default()
                })
                .into_iter()
                .collect())
        })
        .read_terminal(|_, _| {
            Ok("> storefront@1.0.0 dev\n> vite\n\n  VITE v7.1.2  ready in 412 ms\n\n  ➜  Local:   http://localhost:5173/\n".to_owned())
        })
        .workspace_facts({
            let st = at(st);
            move |_, ws| Ok(st.lock().facts.get(&ws).cloned().unwrap_or_default())
        })
        .workspace_sessions({
            let st = at(st);
            move |_, (ws, _, _)| Ok(st.lock().sessions.get(&ws).cloned().unwrap_or_default())
        })
        .get_provider_usage(|_, ()| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            let w = |id: &str, label: &str, pct: f64, hours: i64| Window {
                id: id.into(),
                label: label.into(),
                used_pct: pct,
                resets_at: now + hours * 3_600_000,
                ..Default::default()
            };
            Ok(Snapshot {
                providers: Some(vec![
                    ProviderQuota {
                        id: "claude-code".into(),
                        name: "Claude Code".into(),
                        plan: "Max".into(),
                        windows: vec![w("five_hour", "5-hour", 74., 3), w("seven_day", "7-day", 31., 96)],
                        ..Default::default()
                    },
                    ProviderQuota {
                        id: "codex".into(),
                        name: "Codex".into(),
                        error: "Not signed in to Codex".into(),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            })
        })
        .workspace_chat_selection(|_, _| {
            Ok(WorkspaceChatSelection {
                model: "claude-code/claude-sonnet-5-5".into(),
                flags: [("effort".to_owned(), "high".to_owned())].into(),
                mode: "agent".into(),
                simplify: None,
            })
        })
        .workspace_chat_turn_diff({
            let st = at(st);
            move |_, _| {
                Ok(Commit {
                    files: Some(st.lock().files.iter().take(3).cloned().collect()),
                    ..Default::default()
                })
            }
        })
        .diff_vs_base({
            let st = at(st);
            move |_, _| {
                Ok(FileDiffResult {
                    files: Some(st.lock().files.clone()),
                    truncated: false,
                })
            }
        })
        .diff_working({
            let st = at(st);
            move |_, _| {
                Ok(FileDiffResult {
                    files: Some(st.lock().files.iter().take(1).cloned().collect()),
                    truncated: false,
                })
            }
        })
        .get_pr_files({
            let st = at(st);
            move |_, _| Ok(st.lock().files.clone())
        })
        .list_workspace_chats({
            let st = at(st);
            move |_, ws| Ok(chat_tabs(&st.lock(), &ws))
        })
        .create_workspace_chat({
            let st = at(st);
            move |_, ws| {
                let mut st = st.lock();
                st.next_chat += 1;
                let code = format!("PA{}", st.next_chat + 7);
                st.chats.push((ws, code.clone()));
                Ok(WorkspaceChatTab {
                    code,
                    ..Default::default()
                })
            }
        })
        .close_workspace_chat({
            let st = at(st);
            let log = log.clone();
            move |_, (ws, code)| {
                log("close_workspace_chat", json!({ "ws": ws, "code": code }));
                let mut st = st.lock();
                st.chats.retain(|(of, c)| !(*of == ws && *c == code));
                Ok(chat_tabs(&st, &ws))
            }
        })
        .merge_pr({
            let log = log.clone();
            move |seed, (id, method)| {
                log("merge_pr", json!({ "id": id, "method": method }));
                let pr = seed.pr_mut(&id).ok_or_else(|| Error::new("gone"))?;
                pr.state = "Merged".into();
                pr.group = "merged".into();
                Ok(pr.clone())
            }
        })
        .retry_loop({
            let log = log.clone();
            move |seed, id| {
                log("retry_loop", json!({ "ws": id }));
                if let Some(w) = seed.workspace_mut(&id) {
                    w.retryable = false;
                }
                Ok(())
            }
        })
        .list_findings({
            let st = at(st);
            move |_, ws| {
                let st = st.lock();
                Ok(st.findings.iter().filter(|f| f.workspace_id == ws).cloned().collect())
            }
        })
        .stop_workspace({
            let log = log.clone();
            move |_, ws| {
                log("stop_workspace", json!({ "ws": ws }));
                Ok(())
            }
        })
        .fork_workspace_chat({
            let (st, log) = (at(st), log.clone());
            move |_, (ws, code, id)| {
                log("fork_workspace_chat", json!({ "ws": ws, "code": code, "id": id }));
                let mut st = st.lock();
                let code = format!("PA{}", st.chats.len() + 8);
                st.chats.push((ws, code.clone()));
                Ok(WorkspaceChatTab {
                    code,
                    ..Default::default()
                })
            }
        })
        .reset_workspace_chat({
            let log = log.clone();
            move |_, (ws, code, id)| {
                log("reset_workspace_chat", json!({ "ws": ws, "code": code, "id": id }));
                Ok(())
            }
        })
        .mark_workspace_unread({
            let log = log.clone();
            move |_, ws| {
                log("mark_workspace_unread", json!({ "ws": ws }));
                Ok(())
            }
        })
        .remember_workspace_chat_selection({
            let log = log.clone();
            move |_, (ws, code, _, _, mode, on): (String, String, String, BTreeMap<String, String>, String, Option<bool>)| {
                log("remember_workspace_chat_selection", json!({ "ws": ws, "code": code, "mode": mode, "on": on }));
                Ok(())
            }
        })
        .cancel_workspace_message({
            let (st, log) = (at(st), log.clone());
            let services = services.clone();
            move |_, (ws, code)| {
                log("cancel_workspace_message", json!({ "ws": ws, "code": code }));
                set_busy(&st, services.get().expect("services"), &(ws, code), false);
                Ok(())
            }
        })
        .move_workspace({
            let log = log.clone();
            move |_, (id, machine, stop): (String, String, bool)| {
                let args = json!({ "workspace": id, "machine": machine, "stop": stop });
                log("move_workspace", args);
                Ok(id)
            }
        })
        .cancel_move({
            let log = log.clone();
            move |_, id: String| {
                log("cancel_move", json!({ "workspace": id }));
                Ok(())
            }
        })
        .recover_workspace({
            let log = log.clone();
            move |_, (id, machine): (String, String)| {
                log("recover_workspace", json!({ "workspace": id, "machine": machine }));
                Ok(())
            }
        })
        .start_sandbox({
            let log = log.clone();
            move |_, start: recur_services::api::SandboxStart| {
                log("start_sandbox", json!({ "profile": start.profile, "project": start.start.project_id, "text": start.start.text, "model": start.start.model }));
                Ok("WS-NEW".to_owned())
            }
        })
        .sandbox_action({
            let log = log.clone();
            move |_, (id, action): (String, recur_services::api::SandboxAction)| {
                log("sandbox_action", json!({ "workspace": id, "action": action }));
                Ok(())
            }
        })
        .ensure_project({
            let (log, fake) = (log.clone(), Arc::clone(fake));
            move |_, (machine, project): (String, String)| {
                log("ensure_project", json!({ "project": project }));
                if let Some(f) = fake.get() {
                    f.machines().set_up(&machine, &project);
                }
                Ok(project)
            }
        })
        .save_status(|_, _| {
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            Ok(recur_services::api::SaveStatus {
                saved_at: at - 5 * 60_000,
                keeper: "mini".into(),
                ..Default::default()
            })
        })
        .create_workspace(move |seed, (project, name, base, mode, prompt, _, _)| {
            log_e("create_workspace", json!({ "project": project, "name": name, "base": base, "mode": mode, "prompt": prompt }));
            let w = Workspace {
                id: "WS-NEW".into(),
                project_id: project,
                r#type: "solo".into(),
                phase: "creating".into(),
                short: "New workspace".into(),
                branch: "recur/new".into(),
                base_branch: base,
                ..Default::default()
            };
            seed.workspaces.push(w.clone());
            Ok(w)
        })
        .send_workspace_message({
            let st = at(st);
            move |_, (ws, code, message, model, flags, attachments, mode, display, fresh)| {
                st.lock().calls.entry("send_workspace_message".into()).or_default().push(json!({
                    "ws": ws, "code": code, "text": message, "model": model, "flags": flags,
                    "attachments": attachments.len(), "mode": mode, "display": display, "fresh": fresh,
                }));
                let (st, services) = (Arc::clone(&st), svc_c.get().expect("services").clone());
                Answer::later(async move {
                    let chat = (ws, code);
                    if st.lock().busy.contains(&chat) {
                        st.lock().items.entry(chat.clone()).or_default().push(text("user", &message));
                        services.emit(event("session.user", json!({
                            "workspaceId": chat.0, "code": chat.1, "text": message,
                        })));
                        return Ok("\u{2060}inject".to_owned());
                    }
                    let refs = attachments
                        .iter()
                        .map(|a| {
                            let url = format!("/workspaces/{}/attachments/{}.png", chat.0, a.id);
                            st.lock()
                                .images
                                .insert(url.clone(), (a.mime.clone(), a.data.clone()));
                            ChatImageRef {
                                id: a.id.clone(),
                                name: a.name.clone(),
                                mime: a.mime.clone(),
                                url,
                            }
                        })
                        .collect();
                    run_turn(st, services, chat, message, refs).await;
                    Ok("The working tree is **clean**, and the session tests pass. Nothing else to change.".to_owned())
                })
            }
        })
}

fn seed() -> Seed {
    let mut s = Seed::e2e();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    for (n, w) in s.workspaces.iter_mut().enumerate() {
        w.last_activity_at = now - (n as i64 + 1) * 7 * 60_000;
        w.base_branch = "main".into();
        if w.id == "LOOP-2235" {
            w.plan = Some(Plan {
                summary: "Dark mode through theme tokens".into(),
                body: "## Approach\n\nMove every color to a **token**, then switch tokens.\n"
                    .into(),
                steps: [
                    "Add tokens for both themes",
                    "Replace hard-coded colors",
                    "Add the switch to settings",
                ]
                .map(|t| PlanStep {
                    title: t.into(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
        }
    }
    if let Some(e) = s.escalations.get_mut(NEEDS) {
        e.context = "The ticket says *\"limit bursts to protect the API\"* but not what happens past the limit. The limiter is built and tested below it.".into();
        e.options = Some(
            [
                (
                    "Reject with 429",
                    "simplest",
                    "Clear to clients. Can feel harsh during real spikes.",
                ),
                (
                    "Queue and delay",
                    "smoothest",
                    "Absorbs short bursts. Adds latency under load.",
                ),
                (
                    "Token bucket with refill",
                    "recommended",
                    "Fair, and can be added in this workflow.",
                ),
            ]
            .map(|(text, tag, desc)| EscalationOption {
                text: text.into(),
                tag: tag.into(),
                desc: desc.into(),
            })
            .into(),
        );
    }
    let blank = s.workspaces[0].clone();
    let ws = |id: &str, project: &str, short: &str, branch: &str, diff: (i64, i64)| Workspace {
        id: id.into(),
        project_id: project.into(),
        short: short.into(),
        branch: branch.into(),
        base_branch: "main".into(),
        worktree_path: "/mock/wt".into(),
        diff: DiffStat {
            add: diff.0,
            del: diff.1,
        },
        state: Default::default(),
        group: Default::default(),
        phase: String::new(),
        last_error: String::new(),
        plan: None,
        parent_id: String::new(),
        last_activity_at: now - 3_600_000,
        ..blank.clone()
    };
    let mut add = |w: Workspace| s.workspaces.push(w);
    for (project, branch) in [
        ("storefront", "main"),
        ("payments", "develop"),
        ("marketing", "main"),
    ] {
        add(Workspace {
            is_main: true,
            ..ws(
                &format!("main-{project}"),
                project,
                "Working copy",
                branch,
                (0, 0),
            )
        });
    }
    for (id, short, state, diff) in [
        ("kid-1", "Failure-path tests", "coding", (20, 2)),
        ("kid-2", "Sign-in flow", "merged", (16, 2)),
        ("kid-3", "Session refresh client", "merged", (12, 2)),
    ] {
        add(Workspace {
            parent_id: RUNNING.into(),
            state: state.into(),
            fan_out: Some(recur_domain::ChildFanOut {
                outcome: if state == "merged" {
                    "merged".into()
                } else {
                    String::new()
                },
                ..Default::default()
            }),
            ..ws(id, "storefront", short, &format!("recur/{id}"), diff)
        });
    }
    add(ws(
        "idle-1",
        "storefront",
        "Investigate why the checkout summary sometimes renders twice after a failed payment retry",
        "recur/investigate-checkout-summary-rendering-twice-after-failed-payment-retry",
        (1204, 388),
    ));
    add(ws(
        "idle-2",
        "storefront",
        "Idempotency keys",
        "recur/idempotency",
        (38, 9),
    ));
    add(ws(
        "idle-3",
        "payments",
        "Webhook retries",
        "recur/webhooks",
        (38, 9),
    ));
    for n in 1..=3 {
        add(Workspace {
            schedule_id: "nightly".into(),
            ..ws(
                &format!("night-{n}"),
                "payments",
                &format!("Nightly dependency check {n}"),
                "recur/nightly",
                (2, 2),
            )
        });
    }
    if let Some(w) = s.workspace_mut(RUNNING) {
        w.worktree_path = "/mock/wt".into();
        w.plan = Some(Plan {
            summary: "Bound the session refresh".into(),
            approved: true,
            steps: [
                ("Bound the refresh", "done"),
                ("Cover the failure paths", "in_progress"),
                ("Document the timeout", "todo"),
            ]
            .map(|(t, st)| PlanStep {
                title: t.into(),
                status: st.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
    }
    for p in &mut s.prs {
        if p.id == "482" {
            p.reviewers = vec![
                PrReviewer {
                    login: "dana".into(),
                    state: "approved".into(),
                    ..Default::default()
                },
                PrReviewer {
                    login: "sam-okafor".into(),
                    state: "pending".into(),
                    ..Default::default()
                },
            ];
        }
    }
    s.inbox.push(InboxItem {
        id: "else-1".into(),
        kind: "chat".into(),
        color: "var(--cyan)".into(),
        title: "Ask Recur <b>finished</b>".into(),
        sub: "Two things need you before lunch".into(),
        time: "2h".into(),
        unread: true,
        target: "chat:app:APP".into(),
        ..Default::default()
    });
    s.projects.push(recur_domain::Project {
        id: "old-docs".into(),
        name: "old-docs".into(),
        is_git: true,
        hidden: true,
        ..Default::default()
    });
    s
}

/// Several things that wait, as `demo` asks for them.
fn demo(st: &mut State) {
    let ask = |id: &str, ws: &str, tool: &str, input: Value, summary: &str| PermissionRequest {
        id: id.into(),
        workspace_id: ws.into(),
        agent_code: "PA".into(),
        surface: "chat".into(),
        tool: tool.into(),
        input: input.to_string(),
        summary: summary.into(),
        ..Default::default()
    };
    st.permissions.push(ask(
        "demo-1",
        RUNNING,
        "Bash",
        json!({ "command": "git push --force-with-lease origin recur/oauth-checkout", "description": "Push the rebased branch" }),
        "git push --force-with-lease origin recur/oauth-checkout",
    ));
    let script: String = (1..=60)
        .map(|n| format!("psql \"$DATABASE_URL\" -c 'ALTER TABLE events_{n:02} ADD COLUMN migrated_at timestamptz'\n"))
        .collect();
    st.permissions.push(ask(
        "demo-2",
        "LOOP-2229",
        "Bash",
        json!({ "command": script, "description": "Run the migration", "timeout": 600000 }),
        "psql \"$DATABASE_URL\" -c 'ALTER TABLE events_01 …",
    ));
    st.questions.push(UserQuestion {
        id: "demo-q".into(),
        workspace_id: "LOOP-2224".into(),
        agent_code: "PA".into(),
        question: "Which **runner** should the flaky checkout test use?".into(),
        context: "It fails one run in nine on `ubuntu-24.04`, always in the payment sheet animation. The release build runs on macOS.".into(),
        options: vec![
            EscalationOption { text: "macos-14".into(), tag: "recommended".into(), desc: "Matches the release build.".into() },
            EscalationOption { text: "ubuntu-24.04".into(), tag: String::new(), desc: "Cheaper, and the animation can be turned off.".into() },
            EscalationOption { text: "Both, and fail on either".into(), tag: String::new(), desc: String::new() },
        ],
        ..Default::default()
    });
}

/// Another machine's: a project the host has too, and one only it has.
fn big_box() -> Seed {
    let mut s = Seed::default();
    let project = |id: &str, name: &str, key: &str| recur_domain::Project {
        id: id.into(),
        name: name.into(),
        join_key: key.into(),
        base_branch: "main".into(),
        is_git: true,
        ..Default::default()
    };
    s.projects
        .push(project("ledger", "ledger", "github.com/acme/ledger"));
    s.workspaces.push(Workspace {
        id: "ledger.brisk-soup_k7mq2xf9".into(),
        project_id: "ledger".into(),
        short: "Close the books at midnight UTC".into(),
        branch: "recur/close-the-books".into(),
        base_branch: "main".into(),
        worktree_path: "/mock/wt".into(),
        last_activity_at: 1,
        diff: DiffStat { add: 12, del: 4 },
        ..Workspace::default()
    });
    s
}

fn big_box_offers() -> recur_services::machines::Known {
    recur_services::machines::Known {
        models: vec![
            recur_services::api::ModelGroup {
                label: "Big box only".into(),
                models: vec![recur_services::api::ModelChoice {
                    model_ref: "claude-code/big".into(),
                    label: "Big model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            recur_services::api::ModelGroup {
                provider: "codex".into(),
                label: "Codex".into(),
                models: vec![recur_services::api::ModelChoice {
                    model_ref: "codex/gpt-big".into(),
                    label: "GPT big".into(),
                    ..Default::default()
                }],
            },
        ],
        ..Default::default()
    }
}

/// A host nobody has used yet.
fn empty_seed() -> Seed {
    let mut s = Seed::e2e();
    s.projects.clear();
    s.workspaces.clear();
    s.prs.clear();
    s.inbox.clear();
    s
}

struct App {
    dir: tempfile::TempDir,
    addr: SocketAddr,
    devices: Arc<Devices>,
    services: Services,
    fake: Arc<Fake>,
    state: Shared,
    server: Option<Server>,
}

impl App {
    async fn serve(&mut self) -> Result<(), String> {
        let server = Server::start(
            self.services.clone(),
            Arc::clone(&self.devices),
            Arc::new(PassThrough(self.services.clone())),
            Options {
                listen: Some(self.addr),
                router: None,
                agents: None,
                relay: (std::env::var("RECUR_RELAY").as_deref() == Ok("n0")).then_some(Relay::N0),
                allow_unencrypted: false,
                name: "mini".into(),
                app: "0.8.0".into(),
                data_dir: self.dir.path().to_owned(),
                limits: Limits {
                    push_anywhere: true,
                    failures: 1000,
                    ..Limits::default()
                },
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        self.addr = server.addr();
        self.server = Some(server);
        Ok(())
    }

    async fn command(&mut self, c: &Value) -> Result<Value, String> {
        let str = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
        let chat = || (str("ws"), str("code"));
        match c["cmd"].as_str().unwrap_or_default() {
            "pair" => Ok(json!(self.devices.new_code(DeviceKind::Phone)?)),
            "url" => Ok(json!(format!("http://{}", self.addr))),
            "qr" => {
                let qr = qrcodegen::QrCode::encode_text(&str("text"), qrcodegen::QrCodeEcc::Low)
                    .map_err(|e| e.to_string())?;
                let n = qr.size();
                let rows: Vec<String> = (0..n)
                    .map(|y| {
                        (0..n)
                            .map(|x| if qr.get_module(x, y) { '1' } else { '0' })
                            .collect()
                    })
                    .collect();
                Ok(json!(rows))
            }
            "emit" => {
                let ev = AppEvent::from_wire(&str("name"), c["data"].clone())
                    .map_err(|e| e.to_string())?;
                self.services.emit(ev);
                Ok(Value::Null)
            }
            "items" => {
                let items =
                    serde_json::from_value(c["items"].clone()).map_err(|e| e.to_string())?;
                self.state.lock().items.insert(chat(), items);
                Ok(Value::Null)
            }
            "facts" => {
                let facts =
                    serde_json::from_value(c["facts"].clone()).map_err(|e| e.to_string())?;
                self.state.lock().facts.insert(str("ws"), facts);
                Ok(Value::Null)
            }
            "sessions" => {
                let sessions =
                    serde_json::from_value(c["sessions"].clone()).map_err(|e| e.to_string())?;
                self.state.lock().sessions.insert(str("ws"), sessions);
                Ok(Value::Null)
            }
            "busy" => {
                set_busy(&self.state, &self.services, &chat(), c["on"] == true);
                Ok(Value::Null)
            }
            "hold" => {
                self.state.lock().held = c["on"] == true;
                Ok(Value::Null)
            }
            "ask" => {
                let p: PermissionRequest =
                    serde_json::from_value(c["permission"].clone()).map_err(|e| e.to_string())?;
                self.state.lock().permissions.push(p.clone());
                self.services.emit(AppEvent::PermissionRequested(p));
                Ok(Value::Null)
            }
            "resolve" => {
                self.state.lock().permissions.clear();
                Ok(Value::Null)
            }
            "question" => {
                let q: UserQuestion =
                    serde_json::from_value(c["question"].clone()).map_err(|e| e.to_string())?;
                let ws = q.workspace_id.clone();
                self.state.lock().questions.push(q.clone());
                self.services.emit(event(
                    "question.asked",
                    json!({ "workspaceId": ws, "question": q }),
                ));
                Ok(Value::Null)
            }
            "demo" => {
                demo(&mut self.state.lock());
                self.services
                    .emit(AppEvent::BriefingUpdated(Default::default()));
                Ok(Value::Null)
            }
            "clear" => {
                let mut st = self.state.lock();
                st.permissions.clear();
                st.questions.clear();
                Ok(Value::Null)
            }
            "unseen" => {
                self.state.lock().unseen.insert(chat());
                Ok(Value::Null)
            }
            "files" => {
                self.state.lock().files =
                    serde_json::from_value(c["files"].clone()).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            }
            "rebranch" => {
                self.fake.with_seed(|s| {
                    if let Some(w) = s.workspace_mut(&str("ws")) {
                        w.branch = str("branch");
                    }
                });
                Ok(Value::Null)
            }
            "finish" => {
                self.fake.simulate_chat_turn_idle(&str("ws"), &str("code"));
                Ok(Value::Null)
            }
            "fail" => {
                self.fake.with_seed(|s| {
                    if let Some(w) = s.workspace_mut(&str("ws")) {
                        w.retryable = true;
                        w.last_error = "The provider's rate limit was reached".into();
                    }
                });
                self.services
                    .emit(AppEvent::BriefingUpdated(Default::default()));
                Ok(Value::Null)
            }
            "retitle" => {
                self.fake.with_seed(|s| {
                    if let Some(w) = s.workspace_mut(&str("ws")) {
                        w.short = str("title");
                    }
                });
                self.services
                    .emit(AppEvent::BriefingUpdated(Default::default()));
                Ok(Value::Null)
            }
            "machine" => {
                let key = self
                    .fake
                    .add_machine(&str("name"), MachineState::Connected, big_box());
                let m = self.fake.machines();
                m.set_known(&key, big_box_offers());
                m.set_services(&key, self.services.clone());
                self.services.emit(event(
                    "machines.changed",
                    json!({ "machine": key, "rows": true }),
                ));
                Ok(json!(key))
            }
            "sandboxes" => {
                let all =
                    serde_json::from_value(c["sandboxes"].clone()).map_err(|e| e.to_string())?;
                *self.fake.machines().sandboxes.lock() = all;
                self.services
                    .emit(event("machines.changed", json!({ "sandboxes": true })));
                Ok(Value::Null)
            }
            "moves" => {
                let moves =
                    serde_json::from_value(c["moves"].clone()).map_err(|e| e.to_string())?;
                *self.fake.machines().moves.lock() = moves;
                self.services
                    .emit(event("machines.changed", json!({ "moves": true })));
                Ok(Value::Null)
            }
            "machine-state" => {
                let state = match c["online"] == true {
                    true => MachineState::Connected,
                    false => MachineState::Offline("It did not answer".into()),
                };
                self.fake.set_machine_state(&str("key"), state);
                Ok(Value::Null)
            }
            "ready" => {
                self.fake.with_seed(|s| {
                    if let Some(w) = s.workspace_mut(&str("ws")) {
                        w.phase = String::new();
                        w.worktree_path = "/mock/worktrees/new".into();
                    }
                });
                self.services.emit(event(
                    "workspace.updated",
                    json!({ "workspaceId": str("ws") }),
                ));
                Ok(Value::Null)
            }
            "calls" => Ok(json!(
                self.state
                    .lock()
                    .calls
                    .get(&str("name"))
                    .cloned()
                    .unwrap_or_default()
            )),
            "focus" => {
                let a = self.fake.attention();
                Ok(json!([a.focus_ws, a.focus_code]))
            }
            "connections" => Ok(json!(self.server.as_ref().map_or(0, Server::connections))),
            "revoke" => {
                for d in self.devices.list() {
                    self.devices.revoke(&d.id).map_err(|e| e.to_string())?;
                }
                Ok(Value::Null)
            }
            "stop" => {
                if let Some(s) = self.server.take() {
                    s.stop().await;
                }
                Ok(Value::Null)
            }
            "serve" => self.serve().await.map(|()| Value::Null),
            "file" => Ok(json!(
                std::fs::read_to_string(self.dir.path().join(str("name"))).unwrap_or_default()
            )),
            other => Err(format!("no command {other:?}")),
        }
    }
}

#[tokio::main]
async fn main() {
    let state = Shared::default();
    let empty = std::env::args().any(|a| a == "--empty");
    if !empty {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let mut st = state.lock();
        st.items
            .insert((RUNNING.into(), "PA".into()), transcript(now));
        st.items
            .insert(("LOOP-2229".into(), "PA".into()), long_chat(300));
        st.files = changed_files();
        st.findings = [
            ("medium", "src/session.go", 37, "The limiter trusts X-Forwarded-For. A client can rotate the header and skip the limit."),
            ("low", "src/session.go", 21, "attempts keeps an entry for every key it has seen."),
        ]
        .into_iter()
        .map(|(sev, path, line, message)| Finding {
            workspace_id: RUNNING.into(),
            file: path.into(),
            line,
            severity: sev.into(),
            message: message.into(),
            status: "open".into(),
            ..Default::default()
        })
        .collect();
    }
    let cell = Arc::new(std::sync::OnceLock::new());
    let seed = if empty { empty_seed() } else { seed() };
    let fakes = Arc::new(std::sync::OnceLock::new());
    let fake = Fake::new(seed, overrides(&state, &cell, &fakes));
    fakes.set(Arc::clone(&fake)).ok();
    let services = fake.services();
    cell.set(services.clone()).ok();
    let dir = tempfile::tempdir().expect("temp dir");
    let mut app = App {
        devices: Arc::new(Devices::open(dir.path()).expect("devices")),
        addr: ([127, 0, 0, 1], 0).into(),
        dir,
        services,
        fake,
        state,
        server: None,
    };
    app.serve().await.expect("listen");
    let node = app
        .server
        .as_ref()
        .and_then(Server::p2p)
        .map(|a| a.id.to_string());
    println!(
        "{}",
        json!({ "ready": format!("http://{}", app.addr), "node": node })
    );
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(c) => app.command(&c).await,
            Err(e) => Err(e.to_string()),
        };
        println!(
            "{}",
            match answer {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "error": e }),
            }
        );
    }
}
