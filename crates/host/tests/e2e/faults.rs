//! Losing the client, the network and the host in the middle of agent turns.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use recur_domain::ChatItem;
use recur_services::AppEvent;

use crate::desk::{Desk, until};
use crate::kit::{Kit, each};
use crate::model::{Say, gate, text};
use crate::net::Proxy;

const ALL: [Kit; 3] = [Kit::Harness, Kit::Claude, Kit::Codex];

async fn said(desk: &Desk, mark: usize, ws: &str, what: &str) {
    desk.wait(mark, what, |e| match e {
        AppEvent::SessionDelta(d) if d.tag.workspace_id == ws && d.text.contains(what) => Some(()),
        _ => None,
    })
    .await;
}

fn texts(items: &[ChatItem]) -> Vec<&str> {
    let rows = items.iter().filter(|i| i.kind == "text");
    rows.map(|i| i.text.trim()).collect()
}

/// Processes whose command names `what`, or that run in `dir`.
fn processes(what: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(what) && !l.contains("ps -axo"))
        .map(str::to_owned)
        .collect()
}

/// The client process goes away in the middle of a turn; the turn goes on, and the client
/// started again has the whole of it.
#[test]
fn the_client_dies_mid_turn() {
    each(&ALL, async |kit: Kit| {
        let mut s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Away").await;
        let hold = gate();
        s.model.script(
            "MARK-AWAY",
            vec![
                vec![text("Before. "), kit.bash("echo tool-output")],
                vec![text("Between. "), Say::Hold(hold.clone()), text("After. ")],
            ],
        );
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "MARK-AWAY");
        said(&s.desk, mark, &ws.id, "Between").await;
        until("what it knows is on disk", || async {
            s.desk.keeps(&ws.id)
        })
        .await;
        s.desk.relaunch().await;
        turn.await.expect_err("the call went with the client");
        let mark = s.desk.mark();
        let items = s.desk.items(&ws.id).await;
        let at = s.desk.services.machines.place(&ws.id);
        assert!(
            texts(&items).starts_with(&["MARK-AWAY", "Before."]),
            "at {at:?}: {items:?}"
        );
        hold.add_permits(1);
        s.desk.idle(mark, &ws.id).await;
        let items = s.desk.items(&ws.id).await;
        assert_eq!(texts(&items), ["MARK-AWAY", "Before.", "Between. After."]);
        assert_eq!(items.iter().filter(|i| i.kind == "tool").count(), 1);
        assert_eq!(s.model.requests("MARK-AWAY").len(), 2);
    });
}

/// The connection is reset in the middle of a stream: the events it missed are replayed, once
/// each, and the send in flight still answers.
#[test]
fn the_connection_is_reset_mid_stream() {
    each(&[Kit::Harness], async |kit: Kit| {
        let s = kit.stage(true).await;
        let proxy = Proxy::start(&s.addr).await;
        let desk = Desk::pair(&s.host, &proxy.target()).await;
        let ws = desk.workspace(&s.project, "Reset").await;
        let hold = gate();
        s.model.script(
            "MARK-RESET",
            vec![vec![
                Say::Flood(20, Duration::from_millis(20)),
                Say::Hold(hold.clone()),
                Say::Flood(20, Duration::from_millis(20)),
            ]],
        );
        let mark = desk.mark();
        let turn = desk.send(&ws.id, "MARK-RESET");
        said(&desk, mark, &ws.id, "word10").await;
        proxy.sever();
        tokio::time::sleep(Duration::from_millis(100)).await;
        hold.add_permits(1);
        let reply = turn.await.unwrap().unwrap();
        assert!(reply.starts_with("word0 word1 "), "{reply}");
        assert!(proxy.connections() >= 2);
        desk.idle(mark, &ws.id).await;
        let seqs: Vec<i64> = desk
            .since(mark)
            .iter()
            .filter_map(|e| match e {
                AppEvent::SessionDelta(d) if d.tag.workspace_id == ws.id => d.seq,
                _ => None,
            })
            .collect();
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "in order, once: {seqs:?}"
        );
        assert_eq!(texts(&desk.items(&ws.id).await).len(), 2);
    });
}

/// The network swallows everything without closing: the client notices by itself, reconnects and
/// has the truth. A minute of silence, so not in the normal run:
/// `cargo nextest run -p recur-host --run-ignored only goes_silent`.
#[test]
#[ignore = "waits out a minute of silence"]
fn the_network_goes_silent_mid_stream() {
    each(&[Kit::Harness], async |kit: Kit| {
        let s = kit.stage(true).await;
        let proxy = Proxy::start(&s.addr).await;
        let desk = Desk::pair(&s.host, &proxy.target()).await;
        let ws = desk.workspace(&s.project, "Silent").await;
        s.model.script(
            "MARK-SILENT",
            vec![vec![
                text("Start. "),
                Say::Flood(100, Duration::from_millis(50)),
            ]],
        );
        let mark = desk.mark();
        let turn = desk.send(&ws.id, "MARK-SILENT");
        said(&desk, mark, &ws.id, "word3").await;
        proxy.silence(true);
        let began = Instant::now();
        while desk.online() {
            assert!(began.elapsed() < Duration::from_secs(90), "never noticed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("noticed after {:?}", began.elapsed());
        let offline = Instant::now();
        let list = desk.services.workspaces.list_workspaces().await.unwrap();
        assert!(offline.elapsed() < Duration::from_millis(200));
        assert!(list.iter().any(|w| w.id == ws.id));
        proxy.silence(false);
        proxy.sever();
        desk.connected().await;
        let reply = turn.await.unwrap().unwrap();
        assert!(reply.ends_with("word99"), "{reply}");
        let items = desk.items(&ws.id).await;
        assert_eq!(texts(&items).len(), 2);
        assert!(texts(&items)[1].ends_with("word99"));
    });
}

/// The host is killed in the middle of a turn and started again: it resumes the chat as the
/// desktop does, the client shows that, and no process of the first host is left.
#[test]
fn the_host_is_killed_mid_turn() {
    each(&ALL, async |kit: Kit| {
        let mut s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Killed").await;
        // Unique to this run, and in the tool's command line.
        let tag = format!("7{:07}{}", std::process::id(), kit as u8);
        s.model.script(
            "MARK-KILL",
            vec![
                vec![text("Sleeping. "), kit.bash(&format!("sleep {tag}"))],
                vec![text("Resumed and done. ")],
            ],
        );
        let mark = s.desk.mark();
        let turn = s.desk.send(&ws.id, "MARK-KILL");
        until("the tool runs", || async { !processes(&tag).is_empty() }).await;
        // Codex says so about 100 ms after the process is there.
        until("its row", || async {
            s.desk.items(&ws.id).await.iter().any(|i| i.kind == "tool")
        })
        .await;
        let listed = async || {
            let l = s.desk.services.workspaces.list_workspaces().await.unwrap();
            l.iter().any(|w| w.id == ws.id)
        };
        until("listed", &listed).await;
        let root = s.host.dir.path().display().to_string();
        s.host.kill();
        until("offline", || async { !s.desk.online() }).await;
        assert!(listed().await, "the last rows stay");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let addr = s.addr.clone();
        s.host.restart(&addr);
        s.desk.services.machines.retry(&s.desk.key);
        s.desk.connected().await;
        let e = turn.await.unwrap().unwrap_err();
        assert!(e.message.contains("may or may not have run"), "{e}");
        until("resumed", || async {
            let items = s
                .desk
                .services
                .workspaces
                .workspace_chat_items(&ws.id, "PA")
                .await;
            items.is_ok_and(|i| texts(&i).contains(&"Resumed and done."))
        })
        .await;
        s.desk.idle(mark, &ws.id).await;
        s.desk
            .wait(mark, "a reload", |e| match e {
                AppEvent::MachinesChanged(m) if m.missed && m.machine == s.desk.key => Some(()),
                _ => None,
            })
            .await;
        const CUT: &str = "Interrupted: Recur closed before this turn finished.";
        let items = s.desk.items(&ws.id).await;
        let want = ["MARK-KILL", "Sleeping.", CUT, "Resumed and done."];
        assert_eq!(texts(&items), want);
        let tools: Vec<_> = items.iter().filter(|i| i.kind == "tool").collect();
        assert_eq!((tools.len(), &*tools[0].result), (1, CUT));
        assert!(!tools[0].result_pending);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(processes(&root).is_empty(), "{:#?}", processes(&root));
        let left = processes(&tag);
        if kit == Kit::Harness {
            // The harness died with its host; the command its Bash tool ran did not.
            let _ = Command::new("pkill").args(["-f", &tag]).status();
        } else {
            assert!(left.is_empty(), "{left:#?}");
        }
        assert!(Path::new(&ws.worktree_path).exists());
    });
}

/// Stop ends the tool that runs, not only the agent.
#[test]
fn stop_ends_the_running_tool() {
    each(&ALL, async |kit: Kit| {
        let s = kit.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Stop").await;
        let tag = format!("8{:07}{}", std::process::id(), kit as u8);
        s.model.script(
            "MARK-TOOL",
            vec![vec![kit.bash(&format!("sleep {tag}"))], vec![text("No.")]],
        );
        let turn = s.desk.send(&ws.id, "MARK-TOOL");
        until("the tool runs", || async { !processes(&tag).is_empty() }).await;
        let w = &s.desk.services.workspaces;
        w.cancel_workspace_message(&ws.id, "PA").await.unwrap();
        assert_eq!(turn.await.unwrap().unwrap(), "Stopped by user");
        let end = Instant::now() + Duration::from_secs(5);
        while !processes(&tag).is_empty() {
            assert!(Instant::now() < end, "{kit:?}: {:#?}", processes(&tag));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}
