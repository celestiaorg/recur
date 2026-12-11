//! A phone and a desktop on the same host at once.

use std::time::Duration;

use recur_services::AppEvent;
use serde_json::{Value, json};

use crate::desk::until;
use crate::kit::{Kit, each};
use crate::model::{Say, gate, text};
use crate::net::Phone;

fn streamed(phone: &Phone) -> Vec<&str> {
    let names = phone.events.iter().map(|(n, _)| n.as_str());
    names.filter(|n| n.starts_with("session.")).collect()
}

#[test]
fn a_phone_beside_the_desktop() {
    each(&[Kit::Harness], async |kit: Kit| {
        let s = kit.stage(false).await;
        let ws = s.desk.workspace(&s.project, "Both").await;
        let bare = ws.id.clone();
        let mut phone = Phone::pair(&s.addr, &s.host.code_for("phone")).await;

        // A chat the phone does not show streams nothing to it.
        s.model
            .script("MARK-A", vec![vec![text("Quietly "), text("done.")]]);
        let mark = s.desk.mark();
        s.desk.send(&ws.id, "MARK-A").await.unwrap().unwrap();
        s.desk.idle(mark, &ws.id).await;
        phone.listen(Duration::from_millis(500)).await;
        assert!(streamed(&phone).is_empty(), "{:?}", streamed(&phone));
        assert!(phone.events.iter().any(|(n, _)| n == "agent.updated"));

        // The phone shows the chat and writes to it; the desktop sees both sides, and the phone
        // answers the request the desktop shows.
        phone
            .call(
                "workspaces.set_workspace_chat_focus",
                json!({"workspace_id": bare, "code": "PA"}),
            )
            .await
            .unwrap();
        let hold = gate();
        s.model.script(
            "MARK-B",
            vec![
                vec![
                    text("On it. "),
                    Say::Hold(hold.clone()),
                    kit.asking("touch phone.txt"),
                ],
                vec![text("Touched.")],
            ],
        );
        let mark = s.desk.mark();
        phone
            .begin(
                "phone.send",
                json!({"workspace_id": bare, "code": "PA", "text": "MARK-B from the phone"}),
            )
            .await;
        s.desk
            .wait(mark, "the phone's message", |e| match e {
                AppEvent::SessionUser(u) if u.text.contains("from the phone") => {
                    (u.tag.workspace_id == ws.id).then_some(())
                }
                _ => None,
            })
            .await;
        phone
            .wait("delta", |n, d| {
                n == "session.delta" && d["text"] == "On it. "
            })
            .await;
        hold.add_permits(1);
        let p = s
            .desk
            .wait(mark, "permission.requested", |e| match e {
                AppEvent::PermissionRequested(p) => Some(p.clone()),
                _ => None,
            })
            .await;
        let mine = phone
            .wait("request", |n, _| n == "permission.requested")
            .await;
        assert_eq!(
            p.id,
            format!("{}~{}", s.desk.key, mine["id"].as_str().unwrap())
        );
        let remember = json!({"id": mine["id"], "allow": true, "reason": "", "remember": true});
        phone
            .call("permissions.answer_permission", remember)
            .await
            .unwrap_err();
        let allow = json!({"id": mine["id"], "allow": true, "reason": "", "remember": false});
        phone
            .call("permissions.answer_permission", allow)
            .await
            .unwrap();
        s.desk
            .wait(mark, "permission.resolved", |e| match e {
                AppEvent::PermissionResolved(r) if r.id == p.id && r.allow => Some(()),
                _ => None,
            })
            .await;
        s.desk.idle(mark, &ws.id).await;
        assert!(
            std::path::Path::new(&ws.worktree_path)
                .join("phone.txt")
                .exists()
        );

        // The host sends a new workspace's first message itself.
        s.model
            .script("MARK-C", vec![vec![text("Started from the phone.")]]);
        let project = recur_domain::bare_text(&s.project.id);
        let made = phone
            .call(
                "phone.create",
                json!({"project_id": project, "base_branch": "main", "mode": "agent",
                    "model": "mock/m1", "prompt": "MARK-C please"}),
            )
            .await;
        let made: Value = made.unwrap();
        drop(phone);
        let id = made["id"].as_str().unwrap_or_else(|| panic!("{made}"));
        until("the first message ran", || async {
            let items = s
                .desk
                .services
                .workspaces
                .workspace_chat_items(id, "PA")
                .await;
            items.is_ok_and(|l| l.iter().any(|i| i.text == "Started from the phone."))
        })
        .await;
    });
}
