//! Every method and event through a client that prefixes ids: what the table in `ids.txt` calls
//! an id comes back with its machine, and the host only ever sees its own ids. Strings are
//! samples that name the type and field they are in, so a rule for the wrong JSON key fails.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use futures::{SinkExt as _, StreamExt as _};
use recur_remote::{DeviceKind, METHODS, PROTOCOL, RemoteClient, Scope, Target, event_scope};
use recur_services::{AppEvent, EventHub, Services};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::probe::{Probe, drive_all, events};
use crate::support::Host;

/// `ids.txt`: `Type.field` or `method.argument` to its kind.
static KINDS: LazyLock<BTreeMap<String, &'static str>> = LazyLock::new(|| {
    include_str!("../../ids.txt")
        .lines()
        .filter_map(|l| l.split('#').next()?.trim().split_once(' '))
        .filter(|(name, _)| name.contains('.'))
        .map(|(name, kind)| (name.to_owned(), kind.trim()))
        .collect()
});

fn snake(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// The kind of a Rust field by the names serde uses.
fn kind(owner: &str, field: &str) -> &'static str {
    let owner = match owner {
        // Read through a type of another name.
        "EscalationWire" => "Escalation",
        // A map's key.
        "" => return "",
        o => o,
    };
    let field = snake(field);
    if let Some(k) = KINDS.get(&format!("{owner}.{field}")) {
        return k;
    }
    match field.as_str() {
        "workspace_id" => "workspace",
        "project_id" => "project",
        "pr_id" => "pr",
        _ => "",
    }
}

/// Makes a sample a permanent id, with what it names before it.
const PERMANENT: &str = ".toasty-bagel_k7mq2xf9";

fn is_workspace(kind: &str) -> bool {
    matches!(kind, "workspace" | "target" | "url" | "agent" | "card")
}

/// What a host puts in a field.
pub fn result(permanent: bool, owner: &str, field: &str) -> String {
    let kind = kind(owner, field);
    let mut name = format!("{owner}.{field}");
    if permanent && is_workspace(kind) {
        name += PERMANENT;
    }
    match kind {
        "target" => format!("loop:{name}"),
        "url" => format!("/workspaces/{name}/x"),
        "agent" => format!("{name}-PA"),
        "card" => json!({"children": [{"id": name}]}).to_string(),
        _ => name,
    }
}

/// What a client passes for an argument.
pub fn argument(machine: &str, permanent: bool, owner: &str, field: &str) -> String {
    let name = format!("{owner}.{field}");
    let sep = if machine.is_empty() { "" } else { "~" };
    // The one the machine lists, or one nobody does.
    let workspace = match (permanent, machine) {
        (true, "") => format!("Here{PERMANENT}"),
        (true, _) => result(true, "Workspace", "id"),
        _ => format!("{machine}{sep}{name}"),
    };
    match kind(owner, field) {
        "id" | "project" | "pr" => format!("{machine}{sep}{name}"),
        "workspace" => workspace,
        "text" => format!("see {machine}{sep}{name}"),
        "url" => format!("/workspaces/{workspace}/x"),
        _ => name,
    }
}

const ID_KINDS: &[&str] = &[
    "id",
    "workspace",
    "project",
    "pr",
    "target",
    "url",
    "agent",
    "card",
];

/// A kind that only some values of the type have.
const SOMETIMES: &[(&str, &str)] = &[
    // Ask Recur tabs.
    ("WorkspaceChatTab", "code"),
    ("AgentUpdated", "code"),
    // Flattened: the type is not known here. The callers check these.
    ("", "workspaceId"),
    ("", "code"),
    ("", "id"),
];

/// Compares what the host sent with what arrived, and returns the fields that got a prefix.
fn compare(at: &str, machine: &str, want: &Value, got: &Value, hit: &mut BTreeSet<String>) {
    let prefix = format!("{machine}~");
    match (want, got) {
        (Value::Object(w), Value::Object(g)) => {
            for (k, gv) in g {
                let bare = k.strip_prefix(&prefix).unwrap_or(k);
                let keyed = at.ends_with(".byWorkspace") || at.ends_with(".byProject");
                let keyed = keyed && !k.contains(PERMANENT);
                assert_eq!(bare != k, keyed, "{at}: key {k}");
                let Some(wv) = w.get(bare) else {
                    panic!("{at}: {k} was not sent")
                };
                compare(&format!("{at}.{bare}"), machine, wv, gv, hit);
            }
            assert_eq!(w.len(), g.len(), "{at}");
        }
        (Value::Array(w), Value::Array(g)) => {
            assert_eq!(w.len(), g.len(), "{at}");
            for (w, g) in w.iter().zip(g) {
                compare(at, machine, w, g, hit);
            }
        }
        (Value::String(w), Value::String(g)) => {
            let bare = g.replace(&prefix, "");
            let (owner, field) = named(w);
            let same = bare == *w
                || serde_json::from_str::<Value>(&bare).ok() == serde_json::from_str(w).ok();
            assert!(same, "{at}: {g}");
            let prefixed = bare != *g;
            if !SOMETIMES.contains(&(&*owner, &*field)) {
                let bare = w.contains(PERMANENT);
                let expect = ID_KINDS.contains(&kind(&owner, &field)) && w != "app" && !bare;
                assert_eq!(prefixed, expect, "{at}: {owner}.{field} arrived as {g}");
            }
            if prefixed || w.contains(PERMANENT) {
                hit.insert(format!("{owner}.{field}"));
            }
        }
        (w, g) => assert_eq!(w, g, "{at}"),
    }
}

/// The type and field a sample names.
fn named(sample: &str) -> (String, String) {
    let core = match serde_json::from_str::<Value>(sample) {
        Ok(card) => card["children"][0]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        Err(_) => sample.to_owned(),
    };
    let core = core.strip_prefix("loop:").unwrap_or(&core);
    let core = core.strip_prefix("/workspaces/").unwrap_or(core);
    let core = core.strip_suffix("/x").unwrap_or(core);
    let core = core.strip_suffix("-PA").unwrap_or(core);
    let core = core.strip_suffix(PERMANENT).unwrap_or(core);
    let (owner, field) = core.rsplit_once('.').unwrap_or(("", core));
    (owner.to_owned(), field.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn every_method_keeps_prefixes_on_the_client() {
    every_method(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_method_leaves_permanent_ids_as_they_are() {
    every_method(true).await;
}

async fn every_method(permanent: bool) {
    let probe = Arc::new(Probe {
        named: if permanent { "named+" } else { "named" },
        ..Probe::default()
    });
    let host = Host::start(Services::new(Arc::clone(&probe), EventHub::new())).await;
    let client = host.machine_client(DeviceKind::Desktop).await;
    let machine: &'static str = client.machine_key().unwrap().to_owned().leak();
    let mut hit = BTreeSet::new();
    let drive: &'static str = match permanent {
        true => format!("{machine}+").leak(),
        false => machine,
    };
    for (d, m) in drive_all(&client.services(), drive)
        .into_iter()
        .zip(METHODS)
    {
        let result = d.run.await;
        // A client of one machine does not manage others.
        if m.scope == Scope::None || m.name.starts_with("manager.") {
            assert!(result.is_err(), "{}", m.name);
            continue;
        }
        let (sent, got) = result.unwrap_or_else(|e| panic!("{}: {}", m.name, e.message));
        let arrived = Value::Object(probe.got.lock().get(m.name).cloned().unwrap_or_default().0);
        let text = arrived.to_string();
        assert!(
            !text.contains(machine),
            "{} reached the host: {text}",
            m.name
        );
        let sent = Value::Object(sent.0)
            .to_string()
            .replace(&format!("{machine}~"), "");
        // The settings methods redact credentials.
        if !m.name.starts_with("settings.") {
            let sent: Value = serde_json::from_str(&sent).unwrap();
            assert_eq!(arrived, sent, "{}", m.name);
            compare(m.name, machine, &d.want, &got, &mut hit);
        }
    }
    for (field, kind) in KINDS.iter() {
        let is_type = field.starts_with(|c: char| c.is_ascii_uppercase());
        // Covered by the events, or sampled under another name.
        let elsewhere = [
            "AgentUpdated",
            "AgentStepEvent",
            "SessionTag",
            "TermWire",
            "AppChatTab",
        ]
        .iter()
        .chain(&[
            "LspExit",
            "LspMessage",
            "PermissionResolved",
            "QuestionAnswered",
        ])
        .chain(&["Notify", "WorkspaceUpdated", "SessionInfo", "Escalation"])
        // Only ever an argument.
        .chain(&["WorkspaceStart"])
        .any(|t| field.starts_with(&format!("{t}.")));
        let checked = match permanent {
            true => is_workspace(kind),
            false => ID_KINDS.contains(kind),
        };
        if !is_type || elsewhere || !checked {
            continue;
        }
        assert!(
            hit.iter().any(|h| snake_field(h) == *field),
            "no call returned {field} ({permanent})"
        );
    }
    if permanent {
        return;
    }
    for also in ["WorkspaceChatTab.code", "EscalationWire.id", ".id"] {
        assert!(hit.contains(also), "{also}");
    }
}

fn snake_field(f: &str) -> String {
    let (owner, field) = f.rsplit_once('.').unwrap_or(("", f));
    format!("{owner}.{}", snake(field))
}

/// A host that sends `events` after the hello.
async fn event_host(events: Vec<(String, Value)>, machine: &'static str) -> Target {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        // "t"
        const HASH: &str = "e3b98a4da31a127d4bde6e43033f66ba274cab0eb7eb1c70ec41402bf6273dd8";
        let prove = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let prove: Value = serde_json::from_str(&prove).unwrap();
        let proof = recur_remote::proof(HASH, prove["nonce"].as_str().unwrap(), "n");
        let proof = json!({ "type": "proof", "proof": proof, "nonce": "n" });
        ws.send(Message::text(proof.to_string())).await.unwrap();
        ws.next().await.unwrap().unwrap();
        let mut send = vec![json!({
            "type": "welcome", "protocol": PROTOCOL, "app": "1", "machine": machine, "name": "h",
            "scope": "desktop", "epoch": "e", "seq": 0, "resumed": false,
        })];
        for (i, (name, data)) in events.into_iter().enumerate() {
            send.push(json!({ "type": "event", "seq": i + 1, "name": name, "data": data }));
        }
        for frame in send {
            ws.send(Message::text(frame.to_string())).await.unwrap();
        }
        while ws.next().await.is_some() {}
    });
    target
}

#[tokio::test(flavor = "multi_thread")]
async fn every_event_comes_back_prefixed() {
    every_event(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_event_leaves_permanent_ids_as_they_are() {
    every_event(true).await;
}

async fn every_event(permanent: bool) {
    const MACHINE: &str = "0123456789abcdef0123456789abcdef";
    const KEY: &str = "m0123456789ab";
    let mut sent: Vec<(String, Value)> = events::samples(permanent)
        .into_iter()
        .filter(|(name, _)| event_scope(name) != Scope::None)
        .map(|(name, v)| (name.to_owned(), v))
        .collect();
    for name in ["data", "detached", "exit", "busy", "idle", "open"] {
        let data = json!({"id": "TermWire.id", "workspaceId": "TermWire.workspaceId", "data": ""});
        sent.push((format!("term.{name}"), data));
    }
    let last = (
        "attention.updated".to_owned(),
        json!({
            "byWorkspace": {"W": 1, (format!("K{PERMANENT}")): 1}, "byProject": {"P": 1},
            "workspaceId": "x.workspaceId",
        }),
    );
    sent.push(last);
    let target = event_host(sent.clone(), MACHINE).await;
    let rt = tokio::runtime::Handle::current();
    let client = RemoteClient::connect_machine(&rt, target, "t".into(), MACHINE).unwrap();
    let mut rx = client.services().subscribe();
    let mut hit = BTreeSet::new();
    for (name, want) in &sent {
        let got = tokio::time::timeout(crate::support::PATIENCE, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{name} did not arrive"))
            .unwrap();
        assert_eq!(got.name(), name);
        // What the payload type keeps of what was sent.
        let want = AppEvent::from_wire(name, want.clone()).unwrap().payload();
        compare(name, KEY, &want, &got.payload(), &mut hit);
        if name.starts_with("session.") && !permanent {
            let p = got.payload();
            assert_eq!(p["workspaceId"], format!("{KEY}~.workspaceId"), "{name}");
            assert_eq!(p["code"], format!("{KEY}~.code"), "{name}");
        }
    }
    let workspaces = [
        "AgentUpdated.agentId",
        "Notify.target",
        "WorkspaceUpdated.fromWorkspaceId",
    ];
    if permanent {
        return assert!(workspaces.iter().all(|f| hit.contains(*f)), "{hit:?}");
    }
    for field in [
        "AgentUpdated.agentId",
        "AgentUpdated.code",
        "AgentStepEvent.agentId",
        "TermWire.id",
        "LspExit.id",
        "LspMessage.id",
        "PermissionResolved.id",
        "QuestionAnswered.id",
        "Notify.target",
        "WorkspaceUpdated.hostPrId",
        "WorkspaceUpdated.scheduleId",
        "WorkspaceUpdated.fromWorkspaceId",
    ] {
        assert!(hit.contains(field), "{field} {hit:?}");
    }
}

/// serde also reads a struct from an array, where no field names say which values are ids.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_cannot_send_unprefixed_ids_as_arrays() {
    const MACHINE: &str = "0123456789abcdef0123456789abcdef";
    let sent = [
        json!(["perm-1", "W1", "PA", "loop", "Bash", "{}", "ls", ""]),
        json!({ "id": "perm-2", "workspaceId": "W1" }),
    ];
    let sent = sent.map(|v| ("permission.requested".to_owned(), v)).into();
    let target = event_host(sent, MACHINE).await;
    let rt = tokio::runtime::Handle::current();
    let client = RemoteClient::connect_machine(&rt, target, "t".into(), MACHINE).unwrap();
    let mut rx = client.services().subscribe();
    let first = tokio::time::timeout(crate::support::PATIENCE, rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.payload()["id"], "m0123456789ab~perm-2");
}

#[tokio::test(flavor = "multi_thread")]
async fn another_machine_is_refused() {
    let host = Host::start(Services::new(Arc::<Probe>::default(), EventHub::new())).await;
    let token = host.token(DeviceKind::Desktop).await;
    let rt = tokio::runtime::Handle::current();
    let other = "ffffffffffffffffffffffffffffffff";
    let client = RemoteClient::connect_machine(&rt, host.target(), token, other).unwrap();
    let e = client.connected().await.unwrap_err();
    assert!(e.message.contains("a different machine"), "{}", e.message);

    let client = host.machine_client(DeviceKind::Desktop).await;
    let services = client.services();
    for id in ["W1", "mffffffffffff~W1"] {
        let e = services.workspaces.get_workspace(id).await.unwrap_err();
        assert!(e.message.contains("another machine"), "{}", e.message);
    }
}
