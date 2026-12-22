//! Per-client focus, watches and terminal attachments.

use std::time::Duration;

use recur_term::Event;

use super::Fx;
use super::terminals::ws1;
use crate::app::ClientId;
use crate::events::AppEvent;

#[tokio::test]
async fn term_data_is_addressed_per_client_and_a_drop_detaches() {
    let fx = Fx::new().await;
    ws1(&fx);
    let clients = fx.svc.clients();
    let (a, b) = (clients.connect(), clients.connect());
    assert!(a != b && a != ClientId::IN_PROCESS);
    let mut events = fx.svc.events().subscribe();
    let s = fx.svc.services();
    let info = s.terminal.open_terminal("ws-1", 80, 24).await.unwrap();
    clients.attach_terminal(a, &info.id).unwrap();
    clients.attach_terminal(b, &info.id).unwrap();
    s.terminal
        .write_terminal(&info.id, "echo mark-$((40+2))\n")
        .await
        .unwrap();
    let mut seen = std::collections::HashMap::<u64, String>::new();
    while ![a, b]
        .iter()
        .all(|c| seen.get(&c.viewer()).is_some_and(|t| t.contains("mark-42")))
    {
        let ev = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("terminal output")
            .unwrap();
        if let AppEvent::Term(Event::Data { viewer, data, .. }) = ev {
            seen.entry(viewer)
                .or_default()
                .push_str(&String::from_utf8_lossy(&data));
        }
    }
    assert!(!seen.contains_key(&ClientId::IN_PROCESS.viewer()));

    clients.drop_client(b);
    assert!(clients.attach_terminal(b, &info.id).is_err());
    clients.watch_workspace(b, "ws-1");
    assert!(fx.svc.engine().watched_workspaces().is_empty());
    while events.try_recv().is_ok() {}
    s.terminal
        .write_terminal(&info.id, "echo mark-$((40+3))\n")
        .await
        .unwrap();
    let mut out = String::new();
    while !out.contains("mark-43") {
        let ev = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("terminal output")
            .unwrap();
        if let AppEvent::Term(Event::Data { viewer, data, .. }) = ev {
            assert_eq!(viewer, a.viewer());
            out.push_str(&String::from_utf8_lossy(&data));
        }
    }
    s.terminal.close_terminal(&info.id).await.unwrap();
    fx.close().await;
}
