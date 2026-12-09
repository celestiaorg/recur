//! Agent turns on a real host, driven and watched through the desktop's router, with a scripted
//! model.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use recur_domain::{ChatAttachment, PermissionRequest, Workspace, machine_of};
use recur_platform::openipc::HostRequest;
use recur_services::AppEvent;
use serde_json::json;

use crate::desk::{Desk, stream, until};
use crate::host::git;
use crate::kit::{Kit, Stage, each};
use crate::model::{Say, gate, text};

const ALL: [Kit; 3] = [Kit::Harness, Kit::Claude, Kit::Codex];
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn image() -> Vec<ChatAttachment> {
    vec![ChatAttachment {
        id: "shot1".into(),
        name: "shot.png".into(),
        mime: "image/png".into(),
        data: PNG.into(),
    }]
}

/// Rows of the transcript as `kind:body`.
async fn rows(desk: &Desk, ws: &str) -> Vec<String> {
    desk.items(ws)
        .await
        .iter()
        .filter(|i| i.kind != "turn")
        .map(|i| {
            let body = if i.kind == "tool" { &i.tool } else { &i.text };
            format!("{}:{}:{}", i.role, i.kind, body.trim())
        })
        .collect()
}

async fn said(desk: &Desk, mark: usize, ws: &str, what: &str) {
    desk.wait(mark, what, |e| match e {
        AppEvent::SessionDelta(d) if d.tag.workspace_id == ws && d.text.contains(what) => Some(()),
        _ => None,
    })
    .await;
}

async fn asked(desk: &Desk, mark: usize) -> PermissionRequest {
    desk.wait(mark, "permission.requested", |e| match e {
        AppEvent::PermissionRequested(p) => Some(p.clone()),
        _ => None,
    })
    .await
}

#[test]
fn a_turn_streams_to_the_client() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Stream").await;
        s.model.script(
            "MARK-ONE",
            vec![
                vec![
                    Say::Think("Let me look."),
                    text("First "),
                    text("the file. "),
                    kit.bash("echo from-$((40+2))"),
                ],
                vec![text("All "), text("done.")],
            ],
        );
        let mark = s.desk.mark();
        let reply = s.desk.send(&ws.id, "Please do MARK-ONE").await;
        assert_eq!(reply.unwrap().unwrap(), "First the file. All done.");
        s.desk.idle(mark, &ws.id).await;
        let st = stream(&s.desk.since(mark), &ws.id);
        assert_eq!(st.text, ["First the file. ", "All done."]);
        assert_eq!(st.thinking, ["Let me look."]);
        assert_eq!(st.steps, ["Bash"]);
        assert_eq!(st.results.len(), 1);
        assert!(st.results[0].contains("from-42"), "{st:?}");
        // Partial text came before the whole.
        assert!(st.partial, "{st:?}");
        let mut rows = rows(&s.desk, &ws.id).await;
        rows.sort();
        assert_eq!(
            rows,
            [
                "assistant:text:All done.",
                "assistant:text:First the file.",
                "assistant:thinking:Let me look.",
                "assistant:tool:Bash",
                "user:text:Please do MARK-ONE",
            ]
        );
    });
}

#[test]
fn steer_queue_and_stop() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Steer").await;
        let hold = gate();
        s.model.script(
            "MARK-STEER",
            vec![
                vec![
                    text("Working on it. "),
                    Say::Hold(hold.clone()),
                    kit.bash("sleep 1"),
                ],
                // Claude Code may take the steer as a round of its own.
                vec![text("Steered. ")],
                vec![text("Steered. ")],
            ],
        );
        s.model
            .script("QUEUED-SHOT", vec![vec![text("And the picture.")]]);
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "Do MARK-STEER");
        said(&s.desk, mark, &ws.id, "Working").await;
        let steer = s.desk.send(&ws.id, "Also be BRIEF-PLEASE");
        tokio::time::sleep(Duration::from_millis(100)).await;
        // A message with an image waits for the turn's end.
        let queued = s.desk.send_as(
            &ws.id,
            "QUEUED-SHOT see ⟦attachment:shot1⟧",
            "agent",
            "",
            image(),
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        hold.add_permits(1);
        let steered = steer.await.unwrap().unwrap();
        assert!(steered.contains("inject"), "{steered:?}");
        turn.await.unwrap().unwrap();
        let reply = queued.await.unwrap().unwrap();
        assert_eq!(reply, "And the picture.");
        let seen = s.model.requests("MARK-STEER");
        let first = |what: &str| seen.iter().position(|r| r.to_string().contains(what));
        assert!(first("BRIEF-PLEASE") >= Some(1));
        assert!(first("BRIEF-PLEASE") < first("QUEUED-SHOT"));

        s.model.script(
            "MARK-STOP",
            vec![
                vec![text("Going on "), Say::Hold(gate())],
                vec![text("Back.")],
            ],
        );
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "Now MARK-STOP");
        said(&s.desk, mark, &ws.id, "Going").await;
        let w = &s.desk.services.workspaces;
        w.cancel_workspace_message(&ws.id, "PA").await.unwrap();
        assert_eq!(turn.await.unwrap().unwrap(), "Stopped by user");
        s.desk.idle(mark, &ws.id).await;
        let reply = s.desk.send(&ws.id, "Continue MARK-STOP").await;
        assert_eq!(reply.unwrap().unwrap(), "Back.");
    });
}

#[test]
fn permissions_are_answered_from_any_client() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(false).await;
        let ws = s.desk.workspace(&s.project, "Ask").await;
        s.model.script(
            "MARK-PERM",
            vec![
                vec![kit.asking("touch allowed.txt")],
                vec![kit.asking("touch denied.txt")],
                vec![kit.asking("touch other.txt")],
                vec![text("Done asking.")],
            ],
        );
        let second = Desk::pair(&s.host, &s.desk.target).await;
        let made = |n: &str| Path::new(&ws.worktree_path).join(n).exists();
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "Do MARK-PERM");
        let perms = &s.desk.services.permissions;

        let p = asked(&s.desk, mark).await;
        assert_eq!(machine_of(&p.id), Some(&*s.desk.key));
        assert_eq!(p.workspace_id, ws.id);
        assert!(p.summary.contains("touch allowed.txt"), "{p:?}");
        until("listed", || async {
            let l = perms.list_pending_permissions().await.unwrap();
            l.iter().any(|x| x.id == p.id)
        })
        .await;
        assert!(!made("allowed.txt"));
        let next = s.desk.mark();
        perms
            .answer_permission(&p.id, true, "", false)
            .await
            .unwrap();
        let p = asked(&s.desk, next).await;
        assert!(made("allowed.txt"));

        let next = s.desk.mark();
        perms
            .answer_permission(&p.id, false, "not that one", false)
            .await
            .unwrap();
        let p = asked(&s.desk, next).await;
        assert!(!made("denied.txt"));

        // The other client answers while this one shows it.
        until("shown on the other", || async {
            let l = second.services.permissions.list_pending_permissions().await;
            l.unwrap().iter().any(|x| x.id == p.id)
        })
        .await;
        let next = s.desk.mark();
        let other = &second.services.permissions;
        other
            .answer_permission(&p.id, true, "", false)
            .await
            .unwrap();
        s.desk
            .wait(next, "permission.resolved", |e| match e {
                AppEvent::PermissionResolved(r) if r.id == p.id => Some(()),
                _ => None,
            })
            .await;
        until("gone", || async {
            perms.list_pending_permissions().await.unwrap().is_empty()
        })
        .await;
        let e = perms.answer_permission(&p.id, true, "", false).await;
        assert!(e.unwrap_err().message.contains("no longer waiting"));
        assert_eq!(turn.await.unwrap().unwrap(), "Done asking.");
        assert!(made("other.txt"));
        if kit != Kit::Codex {
            let seen = s.model.requests("MARK-PERM");
            assert!(seen[2].to_string().contains("not that one"), "{}", seen[2]);
        }
    });
}

#[test]
fn a_question_is_answered_from_the_client() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Question").await;
        let options = json!([{"text": "Red"}, {"text": "Blue"}]);
        s.model.script(
            "MARK-Q",
            vec![
                vec![kit.recur(
                    "ask_user",
                    json!({"question": "Which color?", "options": options}),
                )],
                vec![text("Blue it is.")],
                vec![text("Blue it is.")],
            ],
        );
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "Do MARK-Q");
        let q = s
            .desk
            .wait(mark, "question.asked", |e| match e {
                AppEvent::QuestionAsked(q) => Some(q.question.clone()),
                _ => None,
            })
            .await;
        assert_eq!(machine_of(&q.id), Some(&*s.desk.key));
        assert_eq!((&*q.workspace_id, q.options.len()), (&*ws.id, 2));
        turn.await.unwrap().unwrap();
        let mark = s.desk.mark();
        s.desk
            .services
            .questions
            .answer_question(&q.id, "Blue", "", &[])
            .await
            .unwrap();
        said(&s.desk, mark, &ws.id, "Blue it is.").await;
        let seen = s.model.requests("MARK-Q");
        let last = seen.last().unwrap()["input"].to_string()
            + &seen.last().unwrap()["messages"].to_string();
        assert!(last.contains("Blue"), "{last}");
        until("no question", || async {
            let l = s.desk.services.questions.list_pending_questions().await;
            l.unwrap().is_empty()
        })
        .await;
    });
}

#[test]
fn a_child_workspace_shows_up() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Parent").await;
        s.model.script(
            "MARK-PARENT",
            vec![
                vec![kit.recur(
                    "create_workspace",
                    json!({"title": "Child task", "prompt": "Please do CHILD-WORK"}),
                )],
                vec![text("Started it.")],
                vec![text("Read the report.")],
            ],
        );
        s.model
            .script("CHILD-WORK", vec![vec![text("The child is done.")]]);
        let mark = s.desk.mark();
        s.desk
            .send(&ws.id, "Do MARK-PARENT")
            .await
            .unwrap()
            .unwrap();
        said(&s.desk, mark, &ws.id, "Read the report.").await;
        let all = s.desk.services.workspaces.list_workspaces().await.unwrap();
        let child: &Workspace = all.iter().find(|w| w.parent_id == ws.id).expect("child");
        let place = s.desk.services.machines.place(&child.id);
        assert_eq!(place.as_ref(), Some(&s.desk.key));
        assert_eq!(child.project_id, s.project.id);
        let rows = rows(&s.desk, &child.id).await;
        assert!(
            rows.contains(&"assistant:text:The child is done.".to_owned()),
            "{rows:?}"
        );
    });
}

#[test]
fn a_plan_is_approved_from_the_client() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Plan").await;
        s.model.script(
            "MARK-PLAN",
            vec![
                vec![kit.recur(
                    "submit_plan",
                    json!({"summary": "Two steps", "body": "Do one, then two.", "steps": ["One", "Two"]}),
                )],
                vec![text("Planned.")],
            ],
        );
        s.desk
            .send_as(&ws.id, "MARK-PLAN please", "plan", "", Vec::new())
            .await
            .unwrap()
            .unwrap();
        let w = &s.desk.services.workspaces;
        let plan = w.get_workspace(&ws.id).await.unwrap().plan.expect("plan");
        assert_eq!((plan.steps.len(), plan.approved), (2, false));
        assert_eq!(w.approve_plan(&ws.id).await.unwrap(), "Plan approved.");
        let plan = w.get_workspace(&ws.id).await.unwrap().plan.expect("plan");
        assert!(plan.approved);
    });
}

#[test]
fn attachments_and_mentions_arrive() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let other = s.desk.workspace(&s.project, "Other one").await;
        let ws = s.desk.workspace(&s.project, "Mentions").await;
        let term = &s.desk.services.terminal;
        let t = term.open_terminal(&ws.id, 80, 24).await.unwrap();
        term.write_terminal(&t.id, "echo in-the-\"\"terminal\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        s.model.script("MARK-AT", vec![vec![text("Seen.")]]);
        let wire = format!(
            "MARK-AT ⟦attachment:shot1⟧ @README.md @workspace:{} @project:{} @terminal:{}",
            other.id, s.project.id, t.id
        );
        s.desk
            .send_as(&ws.id, &wire, "agent", "", image())
            .await
            .unwrap()
            .unwrap();
        let seen = s.model.requests("MARK-AT");
        let body = seen[0].to_string();
        assert!(!body.contains(&format!("{}~", s.desk.key)), "{body}");
        // Recur gives Codex no images.
        assert!(kit == Kit::Codex || body.contains(PNG), "the image");
        assert!(body.contains("in-the-terminal"), "the terminal: {body}");
        assert!(body.contains(&other.id), "the workspace");

        // The client shows the image back, from the host.
        let items = s.desk.items(&ws.id).await;
        let image = items
            .iter()
            .find_map(|i| i.attachments.first())
            .expect("image");
        let asset = s.desk.services.assets.fetch_asset(&image.url).await;
        let want = base64::engine::general_purpose::STANDARD.decode(PNG);
        assert_eq!(asset.unwrap().body, want.unwrap());
    });
}

#[test]
fn work_is_reviewed_committed_and_merged() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Work").await;
        s.model.script(
            "MARK-WORK",
            vec![
                vec![kit.bash("echo new > made.txt")],
                vec![text("Made it.")],
            ],
        );
        s.desk.send(&ws.id, "MARK-WORK").await.unwrap().unwrap();
        let code = &s.desk.services.code;
        let diff = code.diff_working(&s.project.id, &ws.id).await.unwrap();
        let json = serde_json::to_string(&diff).unwrap();
        assert!(json.contains("made.txt"), "{json}");

        s.model.script(
            "MARK-REVIEW",
            vec![
                vec![kit.recur(
                    "report_finding",
                    json!({"file": "made.txt", "line": 1, "severity": "low", "message": "Says too little"}),
                )],
                vec![text("Filed 1 finding.")],
            ],
        );
        let mark = s.desk.mark();
        s.desk
            .send_as(&ws.id, "MARK-REVIEW", "review", "", Vec::new())
            .await
            .unwrap()
            .unwrap();
        s.desk
            .wait(mark, "findings.updated", |e| match e {
                AppEvent::FindingsUpdated(r) if r.workspace_id == ws.id => Some(()),
                _ => None,
            })
            .await;
        let found = s.desk.services.observatory.list_findings(&ws.id).await;
        let found = found.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].workspace_id, ws.id);
        assert_eq!(found[0].file, "made.txt");

        code.commit(&s.project.id, &ws.id, "Make it").await.unwrap();
        let commits = code.list_commits(&s.project.id, &ws.id).await.unwrap();
        assert_eq!(commits.len(), 1);
        let diff = code.diff_vs_base(&s.project.id, &ws.id).await.unwrap();
        assert!(serde_json::to_string(&diff).unwrap().contains("made.txt"));
        let merged = s.desk.services.workspaces.merge_workspace(&ws.id, "squash");
        let merged = merged.await.unwrap();
        assert_eq!(merged.id, ws.id);
        let repo = s.host.path("repo");
        assert_eq!(git(&repo, &["show", "main:made.txt"]), "new");
    });
}

async fn unseen(s: &Stage, ws: &Workspace) -> bool {
    let tabs = s
        .desk
        .services
        .workspaces
        .list_workspace_chats(&ws.id)
        .await;
    let inbox = s.desk.machine().inbox.get_inbox().await.unwrap();
    let row = inbox
        .iter()
        .any(|i| i.kind == "chat" && i.workspace_id == ws.id);
    let tab = tabs.unwrap()[0].unseen;
    assert_eq!(tab, row, "the tab and the inbox agree");
    tab
}

#[test]
fn unseen_follows_what_clients_look_at() {
    each(&[Kit::Harness], async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Look").await;
        let second = Desk::pair(&s.host, &s.desk.target).await;
        let show = async |d: &Desk, on: bool| {
            let code = if on { "PA" } else { "" };
            d.services.machines.set_app_focused(on);
            d.services
                .workspaces
                .set_workspace_chat_focus(if on { &ws.id } else { "" }, code)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        let mut n = 0;
        let mut turn = async || {
            n += 1;
            let marker = format!("MARK-LOOK{n}.");
            s.model.script(&marker, vec![vec![text("Ok.")]]);
            s.desk.send(&ws.id, &marker).await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        turn().await;
        assert!(unseen(&s, &ws).await, "nobody looks");
        show(&s.desk, true).await;
        assert!(!unseen(&s, &ws).await, "looking at it clears it");
        turn().await;
        assert!(!unseen(&s, &ws).await, "one client looks");
        show(&second, true).await;
        show(&s.desk, false).await;
        turn().await;
        assert!(!unseen(&s, &ws).await, "the other client looks");
        show(&second, false).await;
        turn().await;
        assert!(unseen(&s, &ws).await, "nobody looks again");
        show(&second, true).await;
        assert!(!unseen(&s, &ws).await);
        // A client that dies looking at a chat no longer does.
        drop(second);
        tokio::time::sleep(Duration::from_millis(500)).await;
        turn().await;
        assert!(unseen(&s, &ws).await, "the looker is gone");
    });
}

/// Messages sent one right after the other, as a reconnect resends them, keep their order.
#[test]
fn a_burst_of_messages_keeps_its_order() {
    each(&[Kit::Harness], async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Burst").await;
        for n in 0..10 {
            let hold = gate();
            s.model.script(
                &format!("MARK-BURST{n}."),
                vec![
                    vec![text("Go. "), Say::Hold(hold.clone())],
                    vec![text("Ok. ")],
                ],
            );
            let mark = s.desk.mark();
            let turn = s.desk.send(&ws.id, &format!("MARK-BURST{n}."));
            said(&s.desk, mark, &ws.id, "Go.").await;
            let w = &s.desk.services.workspaces;
            let none = std::collections::BTreeMap::new();
            let say = async |what: &'static str| {
                let text = format!("{what} {n}");
                w.send_workspace_message(&ws.id, "PA", &text, "", &none, &[], "agent", "", false)
                    .await
                    .unwrap()
            };
            let sent = futures::future::join4(say("one"), say("two"), say("three"), say("four"));
            let opened = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                hold.add_permits(1);
            };
            tokio::join!(sent, opened);
            turn.await.unwrap().unwrap();
            s.desk.idle(mark, &ws.id).await;
            let items = s.desk.items(&ws.id).await;
            let mine: Vec<&str> = items
                .iter()
                .filter(|i| i.role == "user" && i.text.ends_with(&format!(" {n}")))
                .map(|i| i.text.split(' ').next().unwrap_or_default())
                .collect();
            assert_eq!(mine, ["one", "two", "three", "four"], "round {n}");
        }
    });
}

/// An update asks for this: it waits for agents that work, unless it is forced.
#[test]
fn a_busy_host_stops_only_when_told() {
    each(&[Kit::Harness], async |kit: Kit| {
        let mut s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Busy").await;
        let hold = gate();
        let held = vec![text("Going. "), Say::Hold(hold.clone())];
        s.model.script("MARK-BUSY", vec![held]);
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "MARK-BUSY");
        said(&s.desk, mark, &ws.id, "Going").await;
        let running = |s: &Stage| {
            let status = s.host.ask(HostRequest::Status).expect("status");
            status.host.expect("host")["running"].clone()
        };
        assert_eq!(running(&s), 1);
        let idle = HostRequest::Stop { if_idle: true };
        let refused = s.host.ask(idle.clone()).expect("asked");
        assert!(
            !refused.ok && refused.error.contains("1 agents"),
            "{refused:?}"
        );
        hold.add_permits(1);
        turn.await.unwrap().unwrap();
        s.desk.idle(mark, &ws.id).await;
        until("idle", || async { running(&s) == 0 }).await;
        assert!(s.host.ask(idle).expect("asked").ok);
        assert!(s.host.child.wait().expect("exit").success());
    });
}
