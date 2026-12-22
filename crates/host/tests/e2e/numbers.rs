//! What being remote costs, printed. Slow, and only meaningful alone on a quiet machine:
//! `cargo nextest run --release -p recur-host --run-ignored only --no-capture -E 'test(numbers::)'`

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use recur_remote::{Router, RouterOptions};
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use recur_store::TokenVault;

use crate::desk::{Desk, until};
use crate::kit::Kit;
use crate::model::{Say, text};
use crate::net::Proxy;

fn run(f: impl Future<Output = ()>) {
    tokio::runtime::Runtime::new().expect("runtime").block_on(f);
}

pub fn spread(what: &str, mut took: Vec<Duration>) {
    took.sort();
    let at = |q: f64| took[((took.len() - 1) as f64 * q) as usize];
    println!(
        "{what}: median {:?}, p95 {:?}, min {:?}, max {:?} (n={})",
        at(0.5),
        at(0.95),
        at(0.0),
        at(1.0),
        took.len()
    );
}

pub async fn time<T, F: Future<Output = T>>(n: usize, f: impl Fn() -> F) -> Vec<Duration> {
    let mut took = Vec::with_capacity(n);
    for _ in 0..n {
        let at = Instant::now();
        std::hint::black_box(f().await);
        took.push(at.elapsed());
    }
    took
}

/// Megabytes resident.
fn rss(pid: u32) -> f64 {
    let out = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let kb: f64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0);
    kb / 1024.0
}

const ROUND_TRIPS: [u64; 3] = [0, 40, 150];

#[test]
#[ignore = "measures"]
fn local_calls_do_not_pay_for_the_router() {
    run(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = Fake::fresh(Overrides::default()).services();
        let (_router, routed) = Router::start(
            local.clone(),
            &tokio::runtime::Handle::current(),
            RouterOptions {
                data_dir: dir.path().to_owned(),
                tokens: std::sync::Arc::new(TokenVault::new(dir.path(), false)),
                machine_id: None,
                device_name: "Laptop".into(),
            },
        );
        let id = local.workspaces.list_workspaces().await.expect("list")[0]
            .id
            .clone();
        for (name, s) in [("direct", &local), ("router", &routed)] {
            time(2000, || s.workspaces.get_workspace(&id)).await;
            let t = time(20_000, || s.workspaces.get_workspace(&id)).await;
            spread(&format!("get_workspace, {name}"), t);
            let t = time(20_000, || s.code.bridge_ping(1)).await;
            spread(&format!("bridge_ping, {name}"), t);
            let t = time(2000, || s.workspaces.list_workspaces()).await;
            spread(&format!("list_workspaces, {name}"), t);
        }
    });
}

#[test]
#[ignore = "measures"]
fn calls_and_keystrokes_over_distance() {
    run(async {
        let s = Kit::Harness.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Near").await;
        let w = &s.desk.services.workspaces;
        let t = time(500, || w.get_workspace(&ws.id)).await;
        spread("no proxy: get_workspace", t);
        // The proxy's timer rounds each way up to a millisecond.
        for rtt in ROUND_TRIPS {
            let proxy = Proxy::start(&s.addr).await;
            let desk = Desk::pair(&s.host, &proxy.target()).await;
            let ws = desk.workspace(&s.project, &format!("Far {rtt}")).await;
            proxy.delay(Duration::from_millis(rtt) / 2);
            let w = &desk.services.workspaces;
            let n = if rtt == 0 { 500 } else { 50 };
            let t = time(n, || w.get_workspace(&ws.id)).await;
            spread(&format!("{rtt} ms: get_workspace"), t);

            let t = &desk.services.terminal;
            let term = t.open_terminal(&ws.id, 80, 24).await.expect("open");
            t.attach_terminal(&term.id).await.expect("attach");
            tokio::time::sleep(Duration::from_secs(1) + Duration::from_millis(rtt)).await;
            let mut echoes = Vec::new();
            for i in 0..40u8 {
                let key = char::from(b'a' + i % 26).to_string();
                let mark = desk.mark();
                let at = Instant::now();
                t.write_terminal(&term.id, &key).await.expect("write");
                desk.wait_quickly(mark, |e| match e {
                    AppEvent::Term(recur_term::Event::Data { id, data, .. })
                        if *id == term.id && data.contains(&key.as_bytes()[0]) =>
                    {
                        Some(())
                    }
                    _ => None,
                })
                .await;
                echoes.push(at.elapsed());
            }
            spread(&format!("{rtt} ms: keystroke echo"), echoes);
            t.close_terminal(&term.id).await.expect("close");

            let at = Instant::now();
            proxy.sever();
            until("lost", || async { !desk.online() }).await;
            desk.connected().await;
            println!("{rtt} ms: back after a reset in {:?}", at.elapsed());
        }
    });
}

#[test]
#[ignore = "measures"]
fn pastes_and_floods_in_a_terminal() {
    run(async {
        let s = Kit::Harness.stage(true).await;
        let pid = s.host.child.id();
        for (rtt, rate) in [(0, 0), (40, 0), (150, 0), (40, 1 << 20)] {
            let proxy = Proxy::start(&s.addr).await;
            let desk = Desk::pair(&s.host, &proxy.target()).await;
            let name = format!("Paste {rtt} {rate}");
            let ws = desk.workspace(&s.project, &name).await;
            proxy.delay(Duration::from_millis(rtt) / 2);
            proxy.rate(rate);
            let t = desk.services.terminal.clone();
            let term = t.open_terminal(&ws.id, 80, 24).await.expect("open");
            t.attach_terminal(&term.id).await.expect("attach");
            let acks = ack(&desk, &term.id);
            t.write_terminal(&term.id, "stty -echo -icanon; cat > pasted\n")
                .await
                .expect("cat");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let line = "x".repeat(63) + "\n";
            let at = Instant::now();
            t.write_terminal(&term.id, &line.repeat(1 << 14))
                .await
                .expect("paste");
            let file = Path::new(&ws.worktree_path).join("pasted");
            until("pasted", || async {
                std::fs::metadata(&file).is_ok_and(|m| m.len() == 1 << 20)
            })
            .await;
            println!("{rtt} ms, {rate} B/s: 1 MB paste in {:?}", at.elapsed());
            t.write_terminal(&term.id, "\x03stty sane; ")
                .await
                .expect("stop");
            tokio::time::sleep(Duration::from_millis(500)).await;

            let (host, client) = (rss(pid), rss(std::process::id()));
            let (before, _) = proxy.bytes();
            desk.forget();
            t.write_terminal(&term.id, "yes\n").await.expect("yes");
            let end = Instant::now() + Duration::from_secs(10);
            let (mut host_peak, mut client_peak) = (host, client);
            while Instant::now() < end {
                host_peak = host_peak.max(rss(pid));
                client_peak = client_peak.max(rss(std::process::id()));
                desk.forget();
                s.desk.forget();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let at = Instant::now();
            t.interrupt_terminal(&term.id).await.expect("interrupt");
            let call = at.elapsed();
            let (after, _) = proxy.bytes();
            println!(
                "{rtt} ms, {rate} B/s: yes for 10 s: {:.1} MB on the wire, host {host:.0} to {host_peak:.0} MB, client {client:.0} to {client_peak:.0} MB, Ctrl-C answered in {call:?}",
                (after - before) as f64 / 1e6
            );
            acks.abort();
            let _ = t.close_terminal(&term.id).await;
        }
    });
}

/// What a pane does: acknowledges what it was sent.
fn ack(desk: &Desk, id: &str) -> tokio::task::JoinHandle<()> {
    let (s, id) = (desk.services.clone(), id.to_owned());
    let mut events = s.subscribe();
    tokio::spawn(async move {
        while let Some(e) = events.recv().await {
            if let AppEvent::Term(recur_term::Event::Data { id: t, data, .. }) = e
                && t == id
            {
                let n = i64::try_from(data.len()).unwrap_or(0);
                let _ = s.terminal.ack_terminal(&id, n).await;
            }
        }
    })
}

#[test]
#[ignore = "measures"]
fn a_long_chat_opens() {
    run(async {
        let s = Kit::Harness.stage(true).await;
        let ws = s.desk.workspace(&s.project, "Long").await;
        let body = "Some words of an answer. ".repeat(24);
        s.model.script("MARK-LONG", vec![vec![text(&body)]; 1000]);
        for i in 0..1000 {
            let turn = s.desk.send(&ws.id, &format!("MARK-LONG message {i}"));
            turn.await.expect("join").expect("sent");
            s.desk.forget();
        }
        let items = s.desk.items(&ws.id).await;
        let json = serde_json::to_string(&items).expect("json").len();
        println!("{} rows, {:.2} MB", items.len(), json as f64 / 1e6);
        for rtt in ROUND_TRIPS {
            let proxy = Proxy::start(&s.addr).await;
            let desk = Desk::pair(&s.host, &proxy.target()).await;
            proxy.delay(Duration::from_millis(rtt) / 2);
            let t = time(5, || desk.items(&ws.id)).await;
            spread(&format!("{rtt} ms: transcript"), t);
            let t = time(5, || open(&desk.services, &ws.id, &s.project.id)).await;
            spread(&format!("{rtt} ms: what opening a workspace asks"), t);
        }
    });
}

/// The calls a workspace view makes as it opens, together as it makes them.
async fn open(s: &Services, ws: &str, project: &str) {
    let w = &s.workspaces;
    let _ = tokio::join!(
        w.get_workspace(ws),
        w.list_workspace_chats(ws),
        w.workspace_chat_items(ws, "PA"),
        w.workspace_chat_selection(ws, "PA"),
        s.observatory.list_findings(ws),
        s.escalation.get_escalation(ws),
        s.agents.list_loop_agents(ws),
        s.terminal.list_terminals(ws),
        s.code.git_status(project, ws),
        s.code.diff_stats(project, ws),
    );
}

#[test]
#[ignore = "measures"]
fn an_unreachable_machine_does_not_delay_the_start() {
    run(async {
        // It accepts and never says a word.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let target = format!("ws://{}", silent.local_addr().expect("addr"));
        let dir = tempfile::tempdir().expect("tempdir");
        let id = "0123456789abcdef0123456789abcdef";
        let saved =
            serde_json::json!([{"id": id, "name": "Gone", "target": target, "device": "d"}]);
        std::fs::write(dir.path().join("machines.json"), saved.to_string()).expect("saved");
        let vault = TokenVault::new(dir.path(), false);
        vault.set(id, Some("token")).expect("token");
        let mut began = Vec::new();
        let mut listed = Vec::new();
        let mut alone = Vec::new();
        for _ in 0..20 {
            let local = Fake::fresh(Overrides::default()).services();
            let at = Instant::now();
            let direct = local.workspaces.list_workspaces().await.expect("list");
            alone.push(at.elapsed());
            let at = Instant::now();
            let (router, services) = Router::start(
                local,
                &tokio::runtime::Handle::current(),
                RouterOptions {
                    data_dir: dir.path().to_owned(),
                    tokens: std::sync::Arc::new(TokenVault::new(dir.path(), false)),
                    machine_id: None,
                    device_name: "Laptop".into(),
                },
            );
            began.push(at.elapsed());
            let at = Instant::now();
            let list = services.workspaces.list_workspaces().await.expect("list");
            listed.push(at.elapsed());
            assert_eq!(list, direct);
            assert!(!services.machines.list()[0].connected());
            drop(router);
        }
        spread("start with an unreachable machine", began);
        spread("its first list_workspaces", listed);
        spread("the same without the router", alone);
    });
}

#[test]
#[ignore = "measures"]
fn memory_and_streaming() {
    run(async {
        let s = Kit::Harness.stage(true).await;
        let pid = s.host.child.id();
        let me = std::process::id();
        tokio::time::sleep(Duration::from_secs(3)).await;
        println!(
            "idle: host {:.0} MB, client process {:.0} MB",
            rss(pid),
            rss(me)
        );

        for (n, every, name, rate) in [
            (10_000, 1, "10,000 events", 0),
            (6000, 10, "60 s of 100 deltas a second", 0),
            (6000, 10, "the same to a 200 KB/s client", 200 << 10),
        ] {
            let proxy = Proxy::start(&s.addr).await;
            let desk = Desk::pair(&s.host, &proxy.target()).await;
            let ws = desk.workspace(&s.project, name).await;
            proxy.rate(rate);
            // Whole paragraphs, as a model writes.
            let mut rounds = vec![Say::Flood(n / 2, Duration::from_millis(every)); 2];
            rounds.insert(1, Say::Think("Hm."));
            let marker = format!("MARK-FLOOD-{}", name.len());
            s.model.script(&marker, vec![rounds]);
            let (before, _) = proxy.bytes();
            let at = Instant::now();
            let mut wait = desk.send(&ws.id, &marker);
            let (mut host, mut client) = (rss(pid), rss(me));
            let mut deltas = 0;
            // Events are counted and dropped: snapshots kept would be most of the memory.
            let mut count = || {
                let seen = desk.since(0);
                desk.forget();
                s.desk.forget();
                let delta = |e: &&AppEvent| matches!(e, AppEvent::SessionDelta(_));
                deltas += seen.iter().filter(delta).count();
            };
            let reply = loop {
                tokio::select! {
                    r = &mut wait => break r,
                    () = tokio::time::sleep(Duration::from_millis(200)) => {
                        count();
                        host = host.max(rss(pid));
                        client = client.max(rss(me));
                    }
                }
            };
            count();
            let took = at.elapsed();
            let reply = reply.expect("join").expect("reply");
            let (after, _) = proxy.bytes();
            let items = desk.items(&ws.id).await;
            let whole = items
                .iter()
                .filter(|i| i.kind == "text")
                .map(|i| i.text.len())
                .sum::<usize>();
            println!(
                "{name}: {took:.1?}, reply {} KB, transcript {} KB, {deltas} deltas at the client, {:.1} MB on the wire, {} connections, host peak {host:.0} MB, client peak {client:.0} MB",
                reply.len() / 1000,
                whole / 1000,
                (after - before) as f64 / 1e6,
                proxy.connections(),
            );
            drop(desk);
            tokio::time::sleep(Duration::from_secs(2)).await;
            println!(
                "after it: host {:.0} MB, client process {:.0} MB",
                rss(pid),
                rss(me)
            );
        }
    });
}
