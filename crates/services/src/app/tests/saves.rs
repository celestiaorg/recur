//! A move through the services, and what a workspace that moved refuses and still answers.

use recur_domain::{
    Finding, IssueRef, PendingLineComment, Place, Pr, PrSource, Project, Refusal, SaveHave,
    SaveManifest, SearchOpts, WorkspaceState,
};

use super::{Fx, FxOpts, git};
use crate::api::EditorSessionPatch;

async fn node(repo: &str) -> Fx {
    let fx = Fx::with(FxOpts {
        file_store: true,
        ..FxOpts::default()
    })
    .await;
    fx.store()
        .add_project(Project {
            id: "proj".into(),
            name: "proj".into(),
            repo_path: repo.into(),
            base_branch: "main".into(),
            ..Project::default()
        })
        .unwrap();
    fx
}

/// Every part of a manifest from one machine to the other, in pieces.
async fn send(a: &Fx, b: &Fx, id: &str, m: &SaveManifest) {
    let st = b.s.saves.begin_import("proj", m).await.unwrap();
    for p in st.missing {
        let mut at = p.received;
        while at < p.size {
            let piece = a.s.saves.read_save_part(id, &p.sha256, at).await.unwrap();
            assert!(!piece.is_empty() && piece.len() < 256 * 1024);
            at =
                b.s.saves
                    .put_save_part(id, &p.sha256, at, &piece)
                    .await
                    .unwrap();
        }
    }
    let st = b.s.saves.prepare_import(id).await.unwrap();
    assert!(st.prepared);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moved_workspace_reads_and_refuses() {
    let seed = Fx::new().await;
    let repo = seed.init_git_repo();
    let there = seed.temp();
    git(&there, &["clone", "-q", &repo, "."]);
    let (a, b) = (node(&repo).await, node(&there).await);
    let ws =
        a.s.workspaces
            .create_workspace("proj", "mover", "main", "agent", "", "", None)
            .await
            .unwrap();
    recur_engine::testing::wait_for(std::time::Duration::from_secs(10), "created", || {
        a.store()
            .workspace(&ws.id)
            .is_some_and(|w| w.phase == "editing")
            && !a.svc.engine.creating_in_flight(&ws.id)
    })
    .await;
    let ws = a.s.saves.make_permanent(&ws.id).await.unwrap();
    let id = ws.id.as_str();
    a.s.code
        .write_file("proj", id, "note.txt", "hello\n")
        .await
        .unwrap();
    a.s.code
        .stage("proj", id, &["note.txt".into()])
        .await
        .unwrap();
    let finding = a.store().add_finding(Finding {
        workspace_id: id.into(),
        message: "look".into(),
        ..Finding::default()
    });
    a.store()
        .add_pr(Pr {
            id: "7".into(),
            number: 7,
            source: PrSource::Local,
            workspace_id: id.into(),
            project_id: "proj".into(),
            pending_comments: vec![PendingLineComment::default()],
            ..Pr::default()
        })
        .unwrap();

    let marks = a.s.saves.list_save_marks().await.unwrap();
    assert_eq!(marks[0].workspace_id, id);
    let have = SaveHave::default();
    let m = a.s.saves.take_save(id, &have).await.unwrap();
    assert_eq!(m.mark, marks[0].mark);
    send(&a, &b, id, &m).await;
    assert!(b.s.workspaces.list_workspaces().await.unwrap().is_empty());
    assert!(b.s.workspaces.get_workspace(id).await.is_err());
    assert_eq!(b.s.saves.list_imports().await.unwrap().len(), 1);

    a.s.saves.quiesce(id, false, 5000, 60000).await.unwrap();
    let held = a.s.code.write_file("proj", id, "x", "x").await.unwrap_err();
    assert_eq!(held.message, Refusal::Moving.to_string());
    let to = Place {
        machine: "m0123456789ab".into(),
        name: "big box".into(),
    };
    let rel = a.s.saves.release(id, &to, 1, &m.digest).await.unwrap();
    let there = b.s.saves.activate(&rel).await.unwrap();
    assert_eq!((there.generation, there.id.as_str()), (1, id));
    assert_eq!(
        b.s.code
            .read_file("proj", id, "note.txt")
            .await
            .unwrap()
            .content,
        "hello\n"
    );
    assert_eq!(
        b.s.code.staged_files("proj", id).await.unwrap(),
        ["note.txt"]
    );
    b.s.code
        .write_file("proj", id, "note.txt", "there\n")
        .await
        .unwrap();

    // The copy: reads.
    let s = &a.s;
    let w = s.workspaces.get_workspace(id).await.unwrap();
    assert_eq!(w.released.unwrap().to, to);
    assert!(s.code.read_file("proj", id, "note.txt").await.is_ok());
    assert!(s.code.working_status("proj", id).await.is_ok());
    assert!(s.code.diff_working("proj", id).await.is_ok());
    assert!(
        s.code
            .search_advanced("proj", id, "hello", &SearchOpts::default())
            .await
            .is_ok()
    );
    assert!(s.workspaces.list_workspace_chats(id).await.is_ok());
    assert!(s.workspaces.workspace_chat_items(id, "PA").await.is_ok());
    assert!(s.observatory.list_findings(id).await.unwrap().len() == 1);
    assert!(s.artifacts.list_artifacts(id).await.is_ok());
    assert!(s.editor_session.get_editor_session(id).await.is_ok());
    assert!(s.prs.get_pr_files("7").await.is_ok());

    // And refuses, naming the place.
    macro_rules! refused {
        ($($call:expr),* $(,)?) => {$(
            let e = $call.await.err().unwrap_or_else(|| panic!("{} ran", stringify!($call)));
            assert_eq!(Refusal::place(&e.message), Some("big box"), "{}: {e}", stringify!($call));
        )*};
    }
    let none = Default::default();
    let issue = IssueRef {
        source: "linear".into(),
        id: "x".into(),
        key: String::new(),
    };
    let paths = ["note.txt".to_owned()];
    refused!(
        s.workspaces
            .send_workspace_message(id, "PA", "hi", "", &none, &[], "", "", false),
        s.workspaces.create_workspace_chat(id),
        s.workspaces.close_workspace_chat(id, "PA"),
        s.workspaces.reopen_workspace_chat(id, "PA"),
        s.workspaces.delete_closed_workspace_chat(id, "PA"),
        s.workspaces.reset_workspace_chat(id, "PA", ""),
        s.workspaces.fork_workspace_chat(id, "PA", "m"),
        s.workspaces.reorder_workspace_chats(id, &[]),
        s.workspaces
            .remember_workspace_chat_simplify(id, "PA", true),
        s.workspaces
            .remember_workspace_chat_prompt_group(id, "PA", ""),
        s.workspaces.apply_provisional_chat_titles(id, "PA", "t"),
        s.workspaces.engage_loop(id, "goal"),
        s.workspaces.engage_loop_with(id, "goal", "", ""),
        s.workspaces.restart_loop(id),
        s.workspaces.resume_loop(id),
        s.workspaces.retry_loop(id),
        s.workspaces.pause_loop(id),
        s.workspaces.stop_loop(id),
        s.workspaces.retry_workspace_setup(id),
        s.workspaces.remove_workspace(id),
        s.workspaces.delete_workspace(id),
        s.workspaces.merge_workspace(id, ""),
        s.workspaces.open_workspace_pr(id, false),
        s.workspaces.pull_workspace_pr(id),
        s.workspaces.push_working_copy(id),
        s.workspaces.update_workspace_with_base(id, ""),
        s.workspaces.update_working_copy_from_remote(id, ""),
        s.workspaces.set_workspace_base_branch(id, "main"),
        s.workspaces.set_workspace_issue(id, &issue),
        s.workspaces.clear_workspace_issue(id),
        s.workspaces.set_workspace_loop_policy(id, "", ""),
        s.workspaces.approve_plan(id),
        s.workspaces.submit_plan(id, "s", "b", &[], &[]),
        s.workspaces.update_plan(id, "p"),
        s.workspaces.update_plan_step(id, "s", "done"),
        s.maestro.send_maestro_message(id, "hi", &[]),
        s.briefing.message_workspace(id, "hi"),
        s.code.write_file("proj", id, "note.txt", "x"),
        s.code.create_file("proj", id, "n"),
        s.code.mkdir("proj", id, "n"),
        s.code.delete("proj", id, "note.txt"),
        s.code.rename("proj", id, "note.txt", "n"),
        s.code.copy("proj", id, "note.txt", "n"),
        s.code
            .replace_in_files("proj", id, "a", "b", &SearchOpts::default()),
        s.code.stage("proj", id, &paths),
        s.code.unstage("proj", id, &paths),
        s.code.discard_file("proj", id, "note.txt"),
        s.code.discard_all("proj", id),
        s.code.commit("proj", id, "m"),
        s.code.commit_staged("proj", id, "m"),
        s.code.generate_commit_message("proj", id),
        s.observatory.add_finding_note(id, &finding.id, "n"),
        s.observatory.create_finding(id, "f", 1, "m", 0),
        s.observatory
            .set_finding_status(id, &finding.id, "resolved"),
        s.observatory.delete_finding_note(id, &finding.id, "n"),
        s.artifacts.delete_artifact(id, "a"),
        s.artifacts.rename_artifact(id, "a", "t"),
        s.escalation.answer_escalation(id, "x", "", ""),
        s.editor_session.clear_editor_session(id),
        s.editor_session
            .update_editor_session(id, &EditorSessionPatch::default()),
        s.terminal.open_terminal(id, 80, 24),
        s.terminal.restore_workspace_terminals(id, 80, 24),
        s.prs.add_pr_comment("7", "f", 1, "b", 0, ""),
        s.prs.close_pr("7"),
        s.prs.merge_pr("7", ""),
        s.prs.reply_pr_comment("7", "c", "b"),
        s.prs.send_back_to_loop("7", &[]),
        s.prs.set_pr_draft("7", true),
        s.prs.submit_review("7", "comment", "b"),
        s.prs.update_pr_details("7", "t", "b"),
        s.prs.update_with_base("7", ""),
        s.saves.take_save(id, &have),
        s.saves.quiesce(id, false, 0, 0),
    );
    // What only looks, or leaves, stays possible.
    assert!(
        s.workspaces
            .mark_workspace_chat_seen(id, "PA")
            .await
            .is_ok()
    );
    assert!(s.briefing.mark_workspace_viewed(id, 0).await.is_ok());
    assert!(
        s.workspaces
            .cancel_workspace_message(id, "PA")
            .await
            .is_ok()
    );
    assert_ne!(
        a.store().workspace(id).unwrap().state,
        WorkspaceState::Stopped
    );
    assert!(
        s.saves
            .discard_copy(id, 1, false, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(s.workspaces.get_workspace(id).await.is_err());
    for fx in [a, b, seed] {
        fx.close().await;
    }
}
