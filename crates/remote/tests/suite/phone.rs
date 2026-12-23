//! What the host serves a phone: the page, its read models, and the limits on its writes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full};
use hyper::{HeaderMap, Request, StatusCode};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use recur_domain::{
    ChatItem, DiffLine, FileDiff, FileDiffResult, MergeMethod, Project, Settings, Workspace,
    WorkspaceChatTab, WorkspaceLandState,
};
use recur_remote::{DeviceKind, METHODS, PHONE_METHODS, Scope};
use recur_services::api::{TermInfo, WorkspaceChatSelection};
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::support::{Host, Raw, until};

async fn get(host: &Host, method: &str, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let tcp = TcpStream::connect(host.addr).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host.addr.to_string())
        .body(Full::new(bytes::Bytes::new()))
        .unwrap();
    let res = send.send_request(req).await.unwrap();
    let (parts, body) = res.into_parts();
    let body = body.collect().await.unwrap().to_bytes().to_vec();
    (parts.status, parts.headers, body)
}

fn fake() -> Services {
    Fake::fresh(Overrides::default()).services()
}

pub async fn phone(host: &Host) -> Raw {
    let token = host.token(DeviceKind::Phone).await;
    let mut raw = host.raw().await;
    assert_eq!(raw.hello(&token, "p", Value::Null).await["type"], "welcome");
    raw
}

#[tokio::test]
async fn the_page_and_its_files_are_served() {
    let host = Host::start(fake()).await;
    let (status, headers, body) = get(&host, "GET", "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-cache");
    let html = String::from_utf8(body).unwrap();
    assert!(!html.contains("{{v}}"));
    let mut paths: BTreeSet<String> = ["/sw.js", "/manifest.webmanifest"].map(String::from).into();
    // Relative, so the website serves the same files under /pair/.
    for part in html.split('"').filter(|p| p.starts_with("a/")) {
        paths.insert(format!("/{part}"));
    }
    let dir = html
        .split("\"a/")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let (_, _, sw) = get(&host, "GET", "/sw.js").await;
    let sw = String::from_utf8(sw).unwrap();
    for name in sw.split('"').filter(|p| {
        [".js", ".css", ".png", ".svg", ".ttf"]
            .iter()
            .any(|e| p.ends_with(e) && !p.contains('/'))
    }) {
        paths.insert(format!("/a/{dir}/{name}"));
    }
    assert!(paths.len() > 15, "{paths:?}");
    for path in &paths {
        let (status, headers, body) = get(&host, "GET", path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!body.is_empty(), "{path}");
        let hashed = path.starts_with("/a/");
        let cache = headers["cache-control"].to_str().unwrap();
        assert_eq!(cache.contains("immutable"), hashed, "{path}");
    }
    // The page's modules only import each other.
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    for file in std::fs::read_dir(&web).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|e| e == "js") {
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                if let Some((_, from)) = line.split_once(" from \"") {
                    let name = from.split('"').next().unwrap().trim_start_matches("./");
                    assert!(paths.contains(&format!("/a/{dir}/{name}")), "{line}");
                }
            }
        }
    }
    for path in [
        "/a/0000000000000000/app.js",
        "/app.js",
        "/../Cargo.toml",
        "/a/../../Cargo.toml",
        "/index.html",
    ] {
        let (status, _, _) = get(&host, "GET", path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _, _) = get(&host, "POST", "/").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&host, "GET", "/dev/pair").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "only `mise run dev:phone` pairs itself"
    );
}

#[tokio::test]
async fn every_answer_carries_the_security_headers() {
    let host = Host::start(fake()).await;
    for path in ["/", "/sw.js", "/manifest.webmanifest", "/health", "/nope"] {
        let (_, h, _) = get(&host, "GET", path).await;
        let csp = h["content-security-policy"].to_str().unwrap();
        for want in [
            "default-src 'none'",
            "script-src 'self'",
            "style-src 'self'",
            "connect-src 'self'",
            "base-uri 'none'",
            "form-action 'none'",
            "frame-ancestors 'none'",
            "require-trusted-types-for 'script'",
        ] {
            assert!(csp.contains(want), "{path}: {csp}");
        }
        for bad in ["unsafe", "http:", "https:", "*"] {
            assert!(!csp.contains(bad), "{path}: {csp}");
        }
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
        assert_eq!(h["referrer-policy"], "no-referrer", "{path}");
        assert_eq!(h["x-frame-options"], "DENY", "{path}");
    }
    let (_, _, html) = get(&host, "GET", "/").await;
    let html = String::from_utf8(html).unwrap();
    assert!(!html.contains("style=") && !html.contains("onload") && !html.contains("<style"));
    assert_eq!(html.matches("<script").count(), 2);
    assert_eq!(html.matches("></script>").count(), 2);
}

/// The allowlist is what the page calls, in both directions.
#[test]
fn the_phone_allowlist_is_what_the_page_calls() {
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    let mut page = BTreeSet::new();
    for file in std::fs::read_dir(web).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_none_or(|e| e != "js") {
            continue;
        }
        for s in std::fs::read_to_string(&path).unwrap().split('"').skip(1) {
            let known = METHODS.iter().any(|m| m.name == s);
            if known || s.starts_with("phone.") || s == "client.set_app_focused" {
                page.insert(s.to_owned());
            }
        }
    }
    let mut allowed: BTreeSet<String> = METHODS
        .iter()
        .filter(|m| m.scope == Scope::Phone)
        .map(|m| m.name.to_owned())
        .collect();
    allowed.extend(PHONE_METHODS.iter().map(|m| (*m).to_owned()));
    allowed.insert("client.set_app_focused".into());
    assert_eq!(page, allowed);
}

#[tokio::test]
async fn read_models_leave_out_what_a_phone_does_not_need() {
    let fake = Fake::fresh(Overrides::default());
    fake.with_seed(|s| {
        s.projects[0] = Project {
            env: "API_KEY=sk-hunter2".into(),
            setup_cmd: "curl hunter2".into(),
            repo_path: "/Users/hunter2/repo".into(),
            ..s.projects[0].clone()
        };
    });
    let host = Host::start(fake.services()).await;
    let mut raw = phone(&host).await;
    for (id, method) in [(1, "phone.home"), (2, "phone.inbox"), (3, "phone.prs")] {
        let f = raw.call(id, method, json!({})).await;
        assert!(f["error"].is_null(), "{f}");
        let text = f["ok"].to_string();
        for leak in ["hunter2", "/mock/worktrees"] {
            assert!(!text.contains(leak), "{method}: {text}");
        }
    }
    let f = raw.call(4, "phone.home", json!({})).await;
    assert_eq!(f["ok"]["projects"].as_array().unwrap().len(), 3);
    let f = raw
        .call(5, "phone.workspace", json!({ "workspace_id": "LOOP-2231" }))
        .await;
    assert_eq!(f["ok"]["branch"], "recur/oauth-checkout");
    let f = raw.call(6, "phone.pr", json!({ "id": "482" })).await;
    assert_eq!(f["ok"]["number"], 482);
    for (id, method) in [
        (7, "projects.list_projects"),
        (8, "workspaces.list_workspaces"),
        (9, "workspaces.workspace_chat_items"),
        (10, "workspaces.send_workspace_message"),
        (11, "workspaces.create_workspace"),
        (12, "terminal.open_terminal"),
        (13, "settings.get_settings"),
        (14, "settings.set_settings"),
        (15, "assets.fetch_asset"),
    ] {
        let f = raw.call(id, method, json!({})).await;
        assert_eq!(f["error"]["code"], "denied", "{method}");
    }
    let f = raw.call(16, "phone.nope", json!({})).await;
    assert_eq!(f["error"]["code"], "unknownMethod");
}

#[tokio::test]
async fn a_phone_may_not_widen_an_answer() {
    let host = Host::start(fake()).await;
    let mut raw = phone(&host).await;
    let answer =
        |remember: Value| json!({ "id": "x", "allow": true, "reason": "", "remember": remember });
    for (id, remember, ok) in [
        (1, json!(true), false),
        (2, json!("yes"), false),
        (3, json!(false), true),
    ] {
        let f = raw
            .call(id, "permissions.answer_permission", answer(remember))
            .await;
        assert_eq!(f["error"].is_null(), ok, "{f}");
    }
    // On a pull request: the project's merge method, the conversation, and an approval.
    let comment = |file: &str| json!({ "pr_id": "482", "file": file, "line": 0, "body": "b", "start_line": 0, "finding_id": "" });
    for (id, method, args, ok) in [
        (
            6,
            "prs.merge_pr",
            json!({ "pr_id": "482", "method": "squash" }),
            false,
        ),
        (
            7,
            "prs.merge_pr",
            json!({ "pr_id": "482", "method": "" }),
            true,
        ),
        (8, "prs.add_pr_comment", comment("src/a.go"), false),
        (9, "prs.add_pr_comment", comment(""), true),
        (
            10,
            "prs.submit_review",
            json!({ "pr_id": "482", "kind": "request", "body": "" }),
            false,
        ),
        (
            11,
            "prs.submit_review",
            json!({ "pr_id": "482", "kind": "", "body": "" }),
            false,
        ),
        (
            12,
            "prs.submit_review",
            json!({ "pr_id": "482", "body": "" }),
            false,
        ),
        (
            13,
            "prs.submit_review",
            json!({ "pr_id": "482", "kind": "approve", "body": "" }),
            true,
        ),
    ] {
        let f = raw.call(id, method, args).await;
        assert_eq!(f["error"].is_null(), ok, "{method}: {f}");
        if !ok {
            assert_eq!(f["error"]["code"], "denied", "{method}");
        }
    }
}

type Sent = Arc<Mutex<Vec<Value>>>;

fn recording(sent: &Sent) -> Overrides {
    let (a, b) = (Arc::clone(sent), Arc::clone(sent));
    Overrides::default()
        .workspace_chat_selection(|_, _| {
            Ok(WorkspaceChatSelection {
                model: "claude-code/opus".into(),
                flags: [("effort".to_owned(), "high".to_owned())].into(),
                mode: "plan".into(),
                simplify: None,
            })
        })
        .create_workspace(move |seed, (project, _, base, mode, prompt, autonomy, _)| {
            a.lock()
                .push(json!(["create", project, base, mode, prompt, autonomy]));
            let w = Workspace {
                id: "W-1".into(),
                project_id: project,
                phase: "creating".into(),
                ..Default::default()
            };
            seed.workspaces.push(w.clone());
            Ok(w)
        })
        .send_workspace_message(
            move |_, (ws, code, text, model, flags, atts, mode, display, fresh)| {
                b.lock().push(json!([
                    ws,
                    code,
                    text,
                    model,
                    flags,
                    atts.len(),
                    mode,
                    display,
                    fresh
                ]));
                Ok("A workflow is running in this tab.".to_owned())
            },
        )
}

#[tokio::test]
async fn a_send_uses_the_tabs_own_model_and_flags() {
    let sent = Sent::default();
    let host = Host::start(Fake::fresh(recording(&sent)).services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(
            1,
            "phone.send",
            json!({
                "workspace_id": "LOOP-2231", "code": "PA", "text": "go on",
                "attachments": [{ "id": "1" }], "display_text": "x", "fresh_session": true,
            }),
        )
        .await;
    // The engine's refusal is not in the transcript, so the phone is told.
    assert_eq!(f["ok"], "A workflow is running in this tab.");
    assert_eq!(
        sent.lock()[0],
        json!(["LOOP-2231", "PA", "go on", "claude-code/opus", { "effort": "high" }, 0, "", "", false])
    );
    let f = raw
        .call(
            2,
            "phone.send",
            json!({ "workspace_id": "LOOP-2231", "code": "PA", "text": " \n" }),
        )
        .await;
    assert_eq!(f["error"]["code"], "badArgs");
    assert_eq!(sent.lock().len(), 1);
    let image = json!({ "id": "p1", "name": "a.png", "mime": "image/png", "data": "iVBORw0KGgo=" });
    let f = raw
        .call(
            3,
            "phone.send",
            json!({ "workspace_id": "LOOP-2231", "code": "PA", "text": "", "images": [image] }),
        )
        .await;
    assert!(f["error"].is_null(), "{f}");
    let got = sent.lock()[1].clone();
    assert_eq!((&got[2], &got[5]), (&json!(""), &json!(1)));
}

#[tokio::test]
async fn a_phone_reads_and_sends_to_ask_recur_as_a_chat_of_no_workspace() {
    let fake = Fake::fresh(Overrides::default());
    fake.with_seed(|s| {
        s.app_chats.push(WorkspaceChatTab {
            code: "AP2".into(),
            title: "Deploys".into(),
            running: true,
            ..Default::default()
        });
    });
    let host = Host::start(fake.services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(1, "phone.workspace", json!({ "workspace_id": "" }))
        .await;
    assert_eq!(f["ok"]["title"], "Ask Recur");
    let tabs = &f["ok"]["tabs"];
    assert_eq!(
        (&tabs[0]["code"], &tabs[0]["running"]),
        (&json!("APP"), &json!(false))
    );
    assert_eq!(
        (&tabs[1]["code"], &tabs[1]["running"]),
        (&json!("AP2"), &json!(true))
    );
    let chat = |code: &str| json!({ "workspace_id": "", "code": code });
    let f = raw.call(2, "phone.chat", chat("APP")).await;
    assert_eq!(
        (&f["ok"]["total"], &f["ok"]["running"]),
        (&json!(0), &json!(false))
    );
    assert_eq!(f["ok"]["pick"]["mode"], "ask", "{f}");
    let f = raw.call(3, "phone.chat", chat("AP2")).await;
    assert_eq!(f["ok"]["running"], true);

    let f = raw.call(4, "phone.models", json!({})).await;
    let model = f["ok"]["groups"][0]["models"][0]["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let send = |code: &str, model: &str, effort: &str| {
        let flags = if effort.is_empty() {
            json!({})
        } else {
            json!({ "effort": effort })
        };
        json!({ "workspace_id": "", "code": code, "text": "what needs me?", "model": model, "flags": flags })
    };
    let f = raw.call(5, "phone.send", send("APP", "", "")).await;
    assert!(f["error"].is_null() && f["ok"].is_null(), "{f}");
    let f = raw.call(6, "phone.send", send("APP", &model, "")).await;
    assert!(f["error"].is_null(), "{f}");
    let f = raw
        .call(7, "phone.send", send("APP", "not.offered", ""))
        .await;
    assert!(f["error"].is_object(), "{f}");
    let f = raw
        .call(8, "phone.send", send("APP", &model, "ludicrous"))
        .await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");
    let f = raw.call(9, "phone.send", send("AP9", "", "")).await;
    assert_eq!(f["error"]["message"], "this chat is gone");
}

#[tokio::test]
async fn a_phone_sees_a_messages_images_and_nothing_else() {
    use recur_domain::ChatImageRef;
    use recur_services::api::{Asset, AssetError};
    let overrides = Overrides::default()
        .workspace_chat_items(|_, _| {
            Ok(vec![ChatItem {
                attachments: vec![ChatImageRef {
                    id: "p1".into(),
                    name: "shot.png".into(),
                    mime: "image/png".into(),
                    url: "/workspaces/LOOP-2231/attachments/p1.png".into(),
                }],
                ..item("user", "text", "look ⟦attachment:p1⟧")
            }])
        })
        .fetch_asset(|_, url| match url.as_str() {
            "/workspaces/LOOP-2231/attachments/p1.png" => Ok(Asset {
                content_type: "image/png".into(),
                body: vec![1, 2, 3],
                ..Default::default()
            }),
            "/workspaces/LOOP-2231/attachments/notes.txt" => Ok(Asset {
                content_type: "text/plain".into(),
                body: b"secret".to_vec(),
                ..Default::default()
            }),
            _ => Err(AssetError::not_found()),
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(
            1,
            "phone.chat",
            json!({ "workspace_id": "LOOP-2231", "code": "PA" }),
        )
        .await;
    let row = &f["ok"]["rows"][0];
    assert_eq!(row["text"], "look");
    assert_eq!(
        row["images"],
        json!([{ "file": "p1.png", "name": "shot.png" }])
    );
    let image = |file: &str| json!({ "workspace_id": "LOOP-2231", "file": file });
    let f = raw.call(2, "phone.image", image("p1.png")).await;
    assert_eq!(f["ok"], "data:image/png;base64,AQID");
    let bad = [
        "notes.txt",
        "../../secrets.json",
        "..",
        "..%2F..%2FOTHER%2Fscreenshots%2Fs.png",
    ];
    for (id, file) in (3..).zip(bad) {
        let f = raw.call(id, "phone.image", image(file)).await;
        assert!(f["ok"].is_null(), "{file}: {f}");
    }
    for (id, ws) in [(10, "OTHER/artifacts/x.svg?"), (11, "LOOP-2231%2F..")] {
        let args = json!({ "workspace_id": ws, "file": "p1.png" });
        let f = raw.call(id, "phone.image", args).await;
        assert!(f["ok"].is_null(), "{ws}: {f}");
    }
}

#[tokio::test]
async fn a_phone_opens_a_workspaces_artifacts() {
    use recur_domain::{Artifact, ArtifactKind};
    use recur_services::api::{Asset, AssetError};
    let art = |id: &str, kind, file: &str| Artifact {
        id: id.into(),
        workspace_id: "LOOP-2231".into(),
        title: format!("{id} title"),
        kind,
        path: format!("workspaces/LOOP-2231/artifacts/{file}"),
        ..Default::default()
    };
    let overrides = Overrides::default()
        .list_artifacts(move |_, _| {
            Ok(vec![
                art("a1", ArtifactKind::Png, "a1.png"),
                art("a2", ArtifactKind::Md, "a2.md"),
                art("a3", ArtifactKind::Html, "a3.html"),
                Artifact {
                    path: "external-file?path=/etc/hosts".into(),
                    ..art("a4", ArtifactKind::Json, "")
                },
                art("a5", ArtifactKind::Json, "../../LOOP-1/artifacts/x.txt"),
                art("a6", ArtifactKind::Html, "a6.html"),
            ])
        })
        .fetch_asset(|_, url| {
            let body = match url.as_str() {
                "/workspaces/LOOP-2231/artifacts/a1.png" => vec![1, 2, 3],
                "/workspaces/LOOP-2231/artifacts/a2.md" => b"# Hi".to_vec(),
                "/workspaces/LOOP-2231/artifacts/a3.html" => b"<script>x</script>".to_vec(),
                "/workspaces/LOOP-2231/artifacts/a6.html" => vec![b'x'; 17 << 20],
                _ => return Err(AssetError::not_found()),
            };
            Ok(Asset {
                body,
                ..Default::default()
            })
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(1, "phone.workspace", json!({ "workspace_id": "LOOP-2231" }))
        .await;
    assert_eq!(
        f["ok"]["artifacts"][1],
        json!({ "id": "a2", "title": "a2 title", "kind": "md" })
    );
    let open = |id: &str| json!({ "workspace_id": "LOOP-2231", "id": id });
    let f = raw.call(2, "phone.artifact", open("a1")).await;
    assert_eq!(f["ok"]["image"], "data:image/png;base64,AQID");
    let f = raw.call(3, "phone.artifact", open("a2")).await;
    assert!(
        f["ok"]["html"].as_str().unwrap().contains("<h1>Hi</h1>"),
        "{f}"
    );
    let f = raw.call(4, "phone.artifact", open("a3")).await;
    assert_eq!(f["ok"]["text"], "<script>x</script>");
    for (n, id) in [(5, "../a1"), (6, "a4"), (7, "a5")] {
        let f = raw.call(n, "phone.artifact", open(id)).await;
        assert!(f["ok"].is_null(), "{f}");
    }
    // Larger than a host's frame: it comes in pieces.
    raw.send(json!({ "type": "call", "id": 8, "method": "phone.artifact", "args": open("a6") }))
        .await;
    let mut whole = String::new();
    loop {
        let f = raw.expect("part").await;
        whole.push_str(f["data"].as_str().unwrap());
        if f["last"] == true {
            break;
        }
    }
    let f: Value = serde_json::from_str(&whole).unwrap();
    assert_eq!(f["ok"]["text"].as_str().map(str::len), Some(17 << 20));
}

#[tokio::test]
async fn a_prompt_action_goes_where_the_desktop_sends_it() {
    let sent = Sent::default();
    let host = Host::start(Fake::fresh(recording(&sent)).services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(1, "phone.commands", json!({ "workspace_id": "LOOP-2231" }))
        .await;
    let slashes: Vec<&str> = f["ok"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["slash"].as_str().unwrap())
        .collect();
    assert!(
        slashes.contains(&"commit") && slashes.contains(&"review-and-fix"),
        "{f}"
    );
    assert_eq!(f["ok"]["skills"][0]["name"], "design-audit");

    let send = |text: &str| json!({ "workspace_id": "LOOP-2231", "code": "MA", "text": text, "mode": "ask" });
    // A workflow's action engages in a chat of its own, in Autopilot.
    raw.call(2, "phone.send", send("/review-and-fix")).await;
    let got = sent.lock()[0].clone();
    assert!(got[1].as_str().unwrap().starts_with("PA"), "{got}");
    assert_eq!(
        (&got[2], &got[6]),
        (&json!("/review-and-fix"), &json!("loop"))
    );
    let f = raw.call(3, "phone.send", send("/commit")).await;
    let code = f["ok"]["code"].as_str().unwrap().to_owned();
    assert!(code.starts_with("PA"), "{f}");
    assert_eq!(f["ok"]["note"], "A workflow is running in this tab.");
    let got = sent.lock()[1].clone();
    assert_eq!(
        (&got[1], &got[2], &got[6]),
        (&json!(code), &json!("/commit"), &json!("agent"))
    );
    let tabs = host
        .services
        .workspaces
        .list_workspace_chats("LOOP-2231")
        .await
        .unwrap();
    assert_eq!(
        tabs.iter().find(|t| t.code == code).unwrap().prompt_group,
        "ops"
    );

    // Text after an action that takes no args is a plain message to the chat it was typed in.
    let args = json!({ "workspace_id": "LOOP-2231", "code": "MA", "text": "/commit and push" });
    let f = raw.call(4, "phone.send", args).await;
    assert!(f["ok"].get("code").is_none(), "{f}");
    let got = sent.lock()[2].clone();
    assert_eq!(
        (&got[1], &got[2]),
        (&json!("MA"), &json!("/commit and push"))
    );
}

#[tokio::test]
async fn an_action_that_ran_nothing_leaves_no_chat() {
    let sent = Sent::default();
    let fake = Fake::fresh(recording(&sent));
    fake.with_seed(|s| {
        s.chats.insert(
            "LOOP-2231".into(),
            vec![WorkspaceChatTab {
                code: "PA".into(),
                title: "Fix the login".into(),
                ..Default::default()
            }],
        );
    });
    let host = Host::start(fake.services()).await;
    let mut raw = phone(&host).await;
    let args = json!({ "workspace_id": "LOOP-2231", "code": "PA", "text": "/commit" });
    let f = raw.call(1, "phone.send", args).await;
    // The fake's transcript stays empty, so the chat opened for /commit is closed again.
    assert_eq!(f["ok"], "A workflow is running in this tab.", "{f}");
    let went = sent.lock()[0][1].as_str().unwrap().to_owned();
    assert_ne!(went, "PA");
    let tabs = host
        .services
        .workspaces
        .list_workspace_chats("LOOP-2231")
        .await
        .unwrap();
    assert!(tabs.iter().all(|t| t.code != went), "{tabs:?}");
}

#[tokio::test]
async fn an_actions_args_complete_on_the_host() {
    let host = Host::start(fake()).await;
    let mut raw = phone(&host).await;
    let complete = |slash: &str, args: &str| json!({ "workspace_id": "LOOP-2231", "slash": slash, "args": args });
    let f = raw
        .call(1, "phone.complete", complete("fix-checks", "li"))
        .await;
    assert_eq!(
        f["ok"]["hits"],
        json!([{ "insert": "lint", "label": "lint", "detail": "fail", "badge": "Check", "inert": false }])
    );
    let f = raw.call(2, "phone.complete", complete("commit", "")).await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");
}

#[tokio::test]
async fn a_phone_chooses_only_what_the_catalog_offers() {
    let sent = Sent::default();
    let host = Host::start(Fake::fresh(recording(&sent)).services()).await;
    let mut raw = phone(&host).await;
    let groups = host.services.settings.list_model_catalog().await.unwrap();
    let model = groups
        .iter()
        .flat_map(|g| &g.models)
        .find(|m| m.flags.len() > 1)
        .unwrap();
    let send = |extra: Value| {
        let mut a = json!({ "workspace_id": "LOOP-2231", "code": "PA", "text": "go" });
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        a
    };
    for (id, extra) in [
        (1, json!({ "mode": "autopilot" })),
        (2, json!({ "mode": "bypassPermissions" })),
        (3, json!({ "mode": " agent" })),
        (4, json!({ "model": "evil" })),
        (
            5,
            json!({ "model": model.model_ref, "flags": { (model.flags[1].id.clone()): "--dangerously" } }),
        ),
        // The chat's own model is not in the catalog, so no flag of it is known.
        (6, json!({ "flags": { "effort": "high" } })),
    ] {
        let f = raw.call(id, "phone.send", send(extra)).await;
        assert_eq!(f["error"]["code"], "badArgs", "{f}");
    }
    assert!(sent.lock().is_empty());
    let last: serde_json::Map<String, Value> = model
        .flags
        .iter()
        .map(|d| (d.id.clone(), json!(d.options.last().unwrap().value)))
        .collect();
    let mut wanted = last.clone();
    wanted.insert("permissionMode".into(), json!("bypassPermissions"));
    let extra = json!({ "mode": "ask", "model": model.model_ref, "flags": wanted });
    let f = raw.call(7, "phone.send", send(extra)).await;
    assert!(f["error"].is_null(), "{f}");
    let got = sent.lock()[0].clone();
    assert_eq!((&got[3], &got[6]), (&json!(model.model_ref), &json!("ask")));
    assert_eq!(got[4], Value::Object(last));
    // A workflow's chat keeps its mode.
    let f = raw
        .call(
            8,
            "phone.send",
            json!({ "workspace_id": "LOOP-2231", "code": "MA", "text": "go", "mode": "agent" }),
        )
        .await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");
}

#[tokio::test]
async fn simplify_is_remembered_through_what_makes_the_session() {
    let sent = Sent::default();
    let (a, b) = (Arc::clone(&sent), Arc::clone(&sent));
    let overrides = recording(&sent)
        .remember_workspace_chat_selection(move |_, (ws, code, model, flags, mode, simplify)| {
            a.lock()
                .push(json!(["selection", ws, code, model, flags, mode, simplify]));
            Ok(())
        })
        .remember_workspace_chat_simplify(move |_, (ws, code, on)| {
            b.lock().push(json!(["simplify", ws, code, on]));
            Ok(())
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    for (id, code) in [(1, "PA"), (2, "MA")] {
        let args =
            json!({ "workspace_id": "LOOP-2231", "code": code, "text": "go", "simplify": false });
        let f = raw.call(id, "phone.send", args).await;
        assert!(f["error"].is_null(), "{f}");
    }
    let sent = sent.lock();
    assert_eq!(
        sent[0],
        json!(["selection", "LOOP-2231", "PA", "claude-code/opus", { "effort": "high" }, "plan", false])
    );
    assert_eq!(sent[2], json!(["simplify", "LOOP-2231", "MA", false]));
}

#[tokio::test]
async fn simplify_on_a_new_pair_chat_names_a_mode() {
    let sent = Sent::default();
    let a = Arc::clone(&sent);
    // As the engine: a new pair chat has no model and no mode yet.
    let overrides = recording(&sent)
        .workspace_chat_selection(|_, _| Ok(WorkspaceChatSelection::default()))
        .remember_workspace_chat_selection(move |_, (_, _, model, _, mode, simplify)| {
            a.lock().push(json!(["selection", model, mode, simplify]));
            Ok(())
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let args = json!({ "workspace_id": "LOOP-2231", "code": "PA", "text": "go", "simplify": true });
    let f = raw.call(1, "phone.send", args).await;
    assert!(f["error"].is_null(), "{f}");
    assert_eq!(sent.lock()[0], json!(["selection", "", "agent", true]));
}

#[tokio::test]
async fn a_diff_is_of_a_changed_file_and_nothing_else() {
    let overrides = Overrides::default()
        .diff_vs_base(|_, _| {
            Ok(FileDiffResult {
                files: Some(vec![FileDiff {
                    path: "src/a.rs".into(),
                    lines: Some(
                        (0..900)
                            .map(|n| DiffLine {
                                r#type: "add".into(),
                                code_html: format!("{n} &lt;b&gt;"),
                                ..Default::default()
                            })
                            .collect(),
                    ),
                    ..Default::default()
                }]),
                truncated: false,
            })
        })
        .file_diff(|_, _| Err(recur_services::Error::new("a path a phone named")))
        .read_file(|_, _| Err(recur_services::Error::new("a path a phone named")));
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let args = |path: &str, from: usize| json!({ "workspace_id": "LOOP-2231", "path": path, "from": from });
    let f = raw.call(1, "phone.diff", args("src/a.rs", 800)).await;
    assert_eq!(f["ok"]["total"], 900);
    assert_eq!(f["ok"]["lines"].as_array().unwrap().len(), 100);
    assert_eq!(f["ok"]["lines"][0]["s"], "800 <b>");
    for (id, path) in [
        (2, "/etc/passwd"),
        (3, "../../etc/passwd"),
        (4, "src/b.rs"),
        (5, "./src/a.rs"),
        (6, ""),
    ] {
        let f = raw.call(id, "phone.diff", args(path, 0)).await;
        assert_eq!(f["error"]["code"], "denied", "{path}: {f}");
    }
    let f = raw
        .call(7, "phone.changes", json!({ "workspace_id": "LOOP-2231" }))
        .await;
    assert!(f["ok"].to_string().len() < 400, "no lines in a list: {f}");
}

#[tokio::test]
async fn the_page_draws_only_icons_the_host_has() {
    let host = Host::start(fake()).await;
    let (_, _, html) = get(&host, "GET", "/").await;
    let html = String::from_utf8(html).unwrap();
    let sprite = html.split('"').find(|p| p.ends_with("icons.svg")).unwrap();
    let (status, headers, svg) = get(&host, "GET", &format!("/{sprite}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/svg+xml");
    let svg = String::from_utf8(svg).unwrap();
    assert!(!svg.contains("<script") && svg.ends_with("</svg>"));
    let src = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut named = Vec::new();
    for dir in ["web", "src/server/phone"] {
        for file in std::fs::read_dir(src.join(dir)).unwrap() {
            let text = std::fs::read(file.unwrap().path()).unwrap();
            let text = String::from_utf8_lossy(&text).into_owned();
            for part in text
                .split("icon(\"")
                .skip(1)
                .chain(text.split("empty(\"").skip(1))
            {
                named.push(part.split('"').next().unwrap().to_owned());
            }
            if dir == "src/server/phone"
                && let Some(icons) = text.split("fn icon").nth(1)
            {
                let body = icons.split("\n    }\n").next().unwrap();
                for arm in body.split("=>").skip(1) {
                    named.extend(arm.split('"').nth(1).map(str::to_owned));
                }
            }
        }
    }
    assert!(named.len() > 40, "{named:?}");
    for name in named {
        assert!(svg.contains(&format!("<symbol id=\"{name}\"")), "{name}");
    }
}

#[tokio::test]
async fn a_phone_starts_autopilot_in_the_workflow_and_policy_it_picked() {
    let sent = Sent::default();
    // As the engine: a code it does not know has no mode of its own, and sends to PA.
    let overrides = recording(&sent).workspace_chat_selection(|_, (_, code)| {
        Ok(WorkspaceChatSelection {
            mode: if code == "PA" { "loop" } else { "" }.into(),
            ..Default::default()
        })
    });
    let fake = Fake::fresh(overrides);
    fake.with_seed(|s| {
        s.chats.insert(
            "LOOP-2231".into(),
            vec![WorkspaceChatTab {
                code: "PA".into(),
                title: "New chat".into(),
                mode: "loop".into(),
                ..Default::default()
            }],
        );
    });
    let host = Host::start(fake.services()).await;
    let mut raw = phone(&host).await;
    let f = raw.call(1, "phone.models", json!({})).await;
    let workflow = f["ok"]["workflows"][0]["id"].as_str().unwrap().to_owned();
    let policy = f["ok"]["policies"][0]["id"].as_str().unwrap().to_owned();
    assert!(f["ok"]["autopilot"]["workflow"].is_string(), "{f}");

    for (id, code) in [(2, "x"), (3, " PA"), (4, ""), (5, "PA99")] {
        let args = json!({ "workspace_id": "LOOP-2231", "code": code, "text": "go" });
        let f = raw.call(id, "phone.send", args).await;
        assert!(f["error"].is_object(), "{code}: {f}");
    }
    let send = |code: &str, workflow: &str| {
        json!({
            "workspace_id": "LOOP-2231", "code": code, "text": "go", "mode": "loop",
            "workflow": workflow, "policy": policy,
        })
    };
    let f = raw.call(6, "phone.send", send("PA", "not.offered")).await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");
    // A workflow's own chat keeps the run it has.
    let f = raw.call(7, "phone.send", send("MA", &workflow)).await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");
    assert!(sent.lock().is_empty());

    let f = raw.call(8, "phone.send", send("PA", &workflow)).await;
    assert!(f["error"].is_null(), "{f}");
    assert_eq!(sent.lock()[0][6], "loop");
    let tabs = host
        .services
        .workspaces
        .list_workspace_chats("LOOP-2231")
        .await
        .unwrap();
    let pa = tabs.iter().find(|t| t.code == "PA").unwrap();
    assert_eq!((&pa.loop_id, &pa.policy_id), (&workflow, &policy));
    let f = raw
        .call(
            9,
            "phone.chat",
            json!({ "workspace_id": "LOOP-2231", "code": "PA" }),
        )
        .await;
    assert_eq!(
        (&f["ok"]["pick"]["workflow"], &f["ok"]["pick"]["policy"]),
        (&json!(workflow), &json!(policy))
    );

    // An action that runs in the Autopilot chat it was typed in keeps the policy picked there.
    let other = raw.call(10, "phone.models", json!({})).await["ok"]["policies"][1]["id"].clone();
    let args = json!({
        "workspace_id": "LOOP-2231", "code": "PA", "text": "/review-and-fix", "policy": other,
    });
    let f = raw.call(11, "phone.send", args).await;
    assert!(f["error"].is_null(), "{f}");
    assert_eq!(sent.lock()[1][1], "PA");
    let tabs = host
        .services
        .workspaces
        .list_workspace_chats("LOOP-2231")
        .await
        .unwrap();
    assert_eq!(
        tabs.iter().find(|t| t.code == "PA").unwrap().policy_id,
        other
    );
}

#[tokio::test]
async fn a_create_sends_its_message_once_the_worktree_is_ready() {
    let sent = Sent::default();
    let fake = Fake::fresh(recording(&sent));
    let host = Host::start(fake.services()).await;
    let mut raw = phone(&host).await;
    let create = |mode: &str, model: &str, prompt: &str| {
        json!({
            "project_id": "storefront", "base_branch": "main", "mode": mode, "model": model,
            "prompt": prompt, "flags": { "x": "y" }, "autonomy": "aggressive",
        })
    };
    for (id, args) in [
        (1, create("loop", "", "go")),
        (2, create("", "", "go")),
        (3, create("bypassPermissions", "", "go")),
        (4, create("agent", "not/offered", "go")),
        (5, create("agent", "", "  ")),
    ] {
        let f = raw.call(id, "phone.create", args).await;
        assert_eq!(f["error"]["code"], "badArgs", "{f}");
    }
    assert!(sent.lock().is_empty());

    let groups = host.services.settings.list_model_catalog().await.unwrap();
    let model = groups[0]
        .models
        .iter()
        .find(|m| !m.flags.is_empty())
        .unwrap();
    let mut args = create("agent", &model.model_ref, "go");
    args["images"] =
        json!([{ "id": "p1", "name": "a.png", "mime": "image/png", "data": "iVBORw0KGgo=" }]);
    let f = raw.call(6, "phone.create", args).await;
    assert_eq!(f["ok"], json!({ "id": "W-1", "code": "PA" }));
    assert_eq!(
        sent.lock()[0],
        json!(["create", "storefront", "main", "agent", "", ""])
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sent.lock().len(), 1, "the worktree is not ready");
    fake.with_seed(|s| {
        let w = s.workspace_mut("W-1").unwrap();
        w.phase.clear();
        w.worktree_path = "/mock".into();
    });
    let ready = AppEvent::from_wire("workspace.updated", json!({ "workspaceId": "W-1" }));
    host.services.emit(ready.unwrap());
    until("the message", || sent.lock().len() == 2).await;
    let got = sent.lock()[1].clone();
    assert_eq!(
        json!([got[0], got[1], got[2], got[3], got[5], got[6]]),
        json!(["W-1", "PA", "go", model.model_ref, 1, "agent"])
    );
    assert!(
        got[4].get("x").is_none() && !got[4].as_object().unwrap().is_empty(),
        "{got}"
    );
}

#[tokio::test]
async fn a_create_remembers_simplify_for_its_first_chat() {
    let sent = Sent::default();
    let (a, b) = (Arc::clone(&sent), Arc::clone(&sent));
    let overrides = recording(&sent)
        .list_workspace_chats(move |_, ws| {
            a.lock().push(json!(["chats", ws]));
            Ok(vec![])
        })
        .remember_workspace_chat_selection(move |_, (ws, code, _, _, mode, simplify)| {
            b.lock()
                .push(json!(["selection", ws, code, mode, simplify]));
            Ok(())
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let args =
        json!({ "project_id": "storefront", "mode": "agent", "prompt": "go", "simplify": false });
    let f = raw.call(1, "phone.create", args).await;
    assert!(f["error"].is_null(), "{f}");
    assert_eq!(
        sent.lock()[1..3],
        [
            json!(["chats", "W-1"]),
            json!(["selection", "W-1", "PA", "agent", false])
        ]
    );
}

fn item(role: &str, kind: &str, text: &str) -> ChatItem {
    ChatItem {
        role: role.into(),
        kind: kind.into(),
        text: text.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_chat_names_what_it_waits_on_and_shows_its_processes_output() {
    let due = chrono::Utc::now() + chrono::Duration::hours(1);
    let overrides = Overrides::default()
        .workspace_chat_items(move |_, _| {
            Ok(vec![ChatItem {
                tool: "mcp__recur__schedule_wakeup".into(),
                input: json!({ "reason": "check CI" }).to_string(),
                result: format!("Wakeup scheduled (in 1h, due {})", due.to_rfc3339()),
                ..item("assistant", "tool", "")
            }])
        })
        .read_terminal(|_, (id, _)| Ok(format!("output of {id}")))
        .list_terminals(|_, _| {
            let bg = |id: &str, by: &str, exited| TermInfo {
                id: id.into(),
                title: id.into(),
                background: true,
                started_by: by.into(),
                exited,
                ..Default::default()
            };
            let shell = TermInfo {
                id: "shell".into(),
                title: "shell".into(),
                ..Default::default()
            };
            Ok(vec![
                bg("web", "PA", false),
                bg("done", "PA", true),
                bg("other", "C2", false),
                shell,
            ])
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let args = json!({ "workspace_id": "LOOP-2231", "code": "PA" });
    let f = raw.call(1, "phone.chat", args).await;
    assert_eq!(
        f["ok"]["background"],
        json!([{ "id": "web", "title": "web" }]),
        "{f}"
    );
    let wakeup = json!({ "at": due.timestamp_millis(), "reason": "check CI" });
    assert_eq!(f["ok"]["wakeup"], wakeup);
    let out = |id: &str| json!({ "workspace_id": "LOOP-2231", "id": id });
    let f = raw.call(2, "phone.terminal", out("web")).await;
    assert_eq!(f["ok"]["text"], "output of web", "{f}");
    assert_eq!(f["ok"]["exited"], false);
    let f = raw.call(3, "phone.terminal", out("shell")).await;
    assert!(
        f["ok"].is_null(),
        "the user's own shell stays off the phone: {f}"
    );
}

#[tokio::test]
async fn a_chat_reports_its_context_fill() {
    let overrides = Overrides::default().workspace_chat_items(|_, _| {
        Ok(vec![
            item("user", "text", "hi"),
            ChatItem {
                input_tokens: 1_000,
                cache_read_tokens: 83_000,
                context_window: 200_000,
                ..item("assistant", "turn", "")
            },
        ])
    });
    let overrides = overrides
        .get_provider_usage(|_, ()| {
            let w = json!([{ "id": "five_hour", "label": "5-hour", "usedPct": 40.0 }]);
            Ok(serde_json::from_value(json!({ "providers": [
                { "id": "claude-code", "name": "Claude", "windows": w },
                { "id": "codex", "name": "Codex", "error": "Not logged in" },
                { "id": "cursor", "name": "Cursor", "error": "Connect" },
                { "id": "chatgpt", "name": "ChatGPT" },
                { "id": "off", "name": "Off", "windows": w },
            ]}))
            .unwrap())
        })
        .get_settings(|_, ()| {
            Ok(Settings {
                disabled_providers: vec!["off".into()],
                ..Default::default()
            })
        });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let f = raw
        .call(
            1,
            "phone.chat",
            json!({ "workspace_id": "LOOP-2231", "code": "PA" }),
        )
        .await;
    let c = &f["ok"]["context"];
    assert_eq!((&c["used"], &c["limit"]), (&json!(84_000), &json!(200_000)));
    assert_eq!(c["tokens"], "84k/200k");
    let f = raw.call(2, "phone.usage", json!({})).await;
    let ids: Vec<_> = f["ok"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["claude-code", "codex"], "{f}");
}

#[tokio::test]
async fn transcripts_come_in_pages_without_tool_bodies() {
    let overrides = Overrides::default().workspace_chat_items(|_, _| {
        let mut items: Vec<ChatItem> = (0..500)
            .map(|n| {
                item(
                    "assistant",
                    "text",
                    &format!("*{n}* <img src=x onerror=alert(1)>"),
                )
            })
            .collect();
        items[0] = ChatItem {
            ts: 1234,
            ..item("user", "text", "go")
        };
        items.push(ChatItem {
            tool: "Bash".into(),
            tool_id: "t".into(),
            tool_input: "x".repeat(1000),
            input: "{\"command\":\"ls\"}".into(),
            result: "y".repeat(100_000),
            ..item("assistant", "tool", "")
        });
        Ok(items)
    });
    let host = Host::start(Fake::fresh(overrides).services()).await;
    let mut raw = phone(&host).await;
    let args = |extra: Value| {
        let mut a = json!({ "workspace_id": "LOOP-2231", "code": "PA" });
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        a
    };
    let f = raw
        .call(1, "phone.chat", args(json!({ "limit": 50 })))
        .await;
    let page = &f["ok"];
    assert_eq!((&page["start"], &page["total"]), (&json!(451), &json!(501)));
    assert_eq!(page["rows"].as_array().unwrap().len(), 50);
    assert!(page.to_string().len() < 20_000, "no tool bodies");
    assert_eq!(page["rows"][0]["i"], 451);
    assert_eq!(page["since"], 1234, "its message is on an earlier page");
    let html = page["rows"][0]["html"].as_str().unwrap();
    assert!(
        html.contains("<em>451</em>") && !html.contains("<img"),
        "{html}"
    );
    let f = raw
        .call(2, "phone.chat", args(json!({ "before": 451, "limit": 50 })))
        .await;
    assert_eq!(f["ok"]["start"], 401);
    let f = raw
        .call(3, "phone.chat", args(json!({ "from": 499 })))
        .await;
    assert_eq!(f["ok"]["rows"].as_array().unwrap().len(), 2);
    let f = raw
        .call(4, "phone.chat", args(json!({ "limit": 1_000_000 })))
        .await;
    assert_eq!(f["ok"]["rows"].as_array().unwrap().len(), 200);
    let f = raw
        .call(5, "phone.step", args(json!({ "tool_id": "t" })))
        .await;
    assert_eq!(f["ok"]["command"], "ls");
    assert_eq!(f["ok"]["result"].as_str().unwrap().len(), 64 * 1024);
    assert_eq!(f["ok"]["cut"], true);
    let f = raw
        .call(6, "phone.step", args(json!({ "tool_id": "" })))
        .await;
    assert_eq!(f["error"]["code"], "service");
    let f = raw
        .call(
            7,
            "phone.markdown",
            json!({ "text": "**a** <script>x</script>" }),
        )
        .await;
    assert_eq!(
        f["ok"],
        "<p><strong>a</strong> &lt;script&gt;x&lt;/script&gt;</p>\n"
    );
}

#[tokio::test]
async fn a_phone_gets_only_the_stream_it_shows() {
    let host = Host::start(fake()).await;
    let mut raw = phone(&host).await;
    let delta = |ws: &str, code: &str| {
        let data = json!({ "workspaceId": ws, "code": code, "text": "t", "replace": true });
        host.services
            .emit(AppEvent::from_wire("session.delta", data).unwrap());
    };
    let marker = || {
        host.services
            .emit(AppEvent::BriefingUpdated(Default::default()))
    };
    delta("W", "PA");
    marker();
    assert_eq!(raw.expect("event").await["name"], "briefing.updated");
    let focus = json!({ "workspace_id": "W", "code": "PA" });
    raw.call(1, "workspaces.set_workspace_chat_focus", focus)
        .await;
    let step = |owner: &str| {
        let data = json!({ "workspaceId": "W", "code": "CO", "ownerCode": owner, "id": "s" });
        host.services
            .emit(AppEvent::from_wire("session.step", data).unwrap());
    };
    delta("W", "PA2");
    step("PA2");
    delta("W", "PA");
    let f = raw.expect("event").await;
    assert_eq!(
        (&f["name"], &f["data"]["code"]),
        (&json!("session.delta"), &json!("PA"))
    );
    step("PA");
    let f = raw.expect("event").await;
    assert_eq!(
        (&f["name"], &f["data"]["code"]),
        (&json!("session.step"), &json!("CO"))
    );
    let clear = json!({ "workspace_id": "", "code": "" });
    raw.call(2, "workspaces.set_workspace_chat_focus", clear)
        .await;
    delta("W", "PA");
    marker();
    assert_eq!(raw.expect("event").await["name"], "briefing.updated");
}

#[tokio::test]
async fn push_subscriptions_are_checked_on_the_host() {
    let host = Host::start(fake()).await;
    let mut raw = phone(&host).await;
    let f = raw.call(1, "phone.push_key", json!({})).await;
    assert_eq!(f["ok"].as_str().unwrap().len(), 87);
    for (id, endpoint) in [
        (2, "http://push.example/x"),
        (3, "https://127.0.0.1/x"),
        (4, "https://localhost/x"),
        (5, "https://[::1]/x"),
    ] {
        let sub = json!({ "endpoint": endpoint, "p256dh": "AA", "auth": "AA" });
        let f = raw
            .call(id, "phone.push_subscribe", json!({ "subscription": sub }))
            .await;
        assert_eq!(f["error"]["code"], "badArgs", "{endpoint}");
    }
    let f = raw.call(6, "phone.push_unsubscribe", json!({})).await;
    assert!(f["error"].is_null());
}

#[tokio::test]
async fn git_actions_are_the_desktops_and_only_those_run() {
    let land = Arc::new(Mutex::new(WorkspaceLandState {
        dirty: true,
        ..Default::default()
    }));
    let state = Arc::new(Mutex::new(String::new()));
    let merged = Sent::default();
    let (l, m, st) = (Arc::clone(&land), Arc::clone(&merged), Arc::clone(&state));
    let fake = Overrides::default()
        .get_workspace(move |_, id| {
            Ok(Workspace {
                id,
                project_id: "storefront".into(),
                worktree_path: "/tmp/w".into(),
                base_branch: "origin/main".into(),
                state: st.lock().as_str().into(),
                ..Default::default()
            })
        })
        .get_project(|_, id| {
            Ok(Project {
                id,
                pr_on_github: true,
                ..Default::default()
            })
        })
        .get_settings(|_, ()| {
            Ok(Settings {
                default_merge_method: MergeMethod::Squash,
                ..Default::default()
            })
        })
        .workspace_land_state(move |_, _| Ok(l.lock().clone()))
        .merge_workspace(move |_, (id, method)| {
            m.lock().push(json!([id, method]));
            Ok(Workspace::default())
        });
    let host = Host::start(Fake::fresh(fake).services()).await;
    let mut raw = phone(&host).await;
    let ws = json!({ "workspace_id": "W-1" });
    let f = raw.call(1, "phone.git_actions", ws.clone()).await;
    assert_eq!(
        f["ok"],
        json!([
            { "action": "commit", "label": "Commit" },
            { "action": "open-pr", "label": "Open PR" },
        ])
    );

    let run = |action: &str| json!({ "workspace_id": "W-1", "action": action });
    let f = raw.call(2, "phone.git", run("merge")).await;
    assert_eq!(f["error"]["code"], "denied", "{f}");
    let f = raw.call(3, "phone.git", run("commit")).await;
    assert_eq!(f["error"]["code"], "badArgs", "{f}");

    *land.lock() = WorkspaceLandState {
        ahead_base: 2,
        ..Default::default()
    };
    let f = raw.call(4, "phone.git_actions", ws.clone()).await;
    assert_eq!(
        f["ok"],
        json!([
            { "action": "merge", "label": "Squash and merge into main" },
            { "action": "open-pr", "label": "Open PR" },
        ])
    );
    let f = raw.call(5, "phone.git", run("merge")).await;
    assert_eq!(f["ok"]["note"], "Squash and merge into main", "{f}");
    assert_eq!(*merged.lock(), [json!(["W-1", "squash"])]);

    // An open PR the person drives may be pushed to; not one the workflow owns.
    *land.lock() = WorkspaceLandState {
        pr_source: "gh".into(),
        pr_id: "pr-9".into(),
        pr_number: 9,
        ahead_remote: 1,
        ..Default::default()
    };
    let f = raw.call(6, "phone.git_actions", ws.clone()).await;
    assert_eq!(
        f["ok"],
        json!([{ "action": "push-pr", "label": "Push to PR #9" }])
    );
    for (id, owned) in [(7, "pr_open"), (8, "escalated")] {
        *state.lock() = owned.into();
        let f = raw.call(id, "phone.git_actions", ws.clone()).await;
        assert_eq!(f["ok"], json!([]), "{owned}");
        let f = raw.call(id + 10, "phone.git", run("push-pr")).await;
        assert_eq!(f["error"]["code"], "denied", "{owned}: {f}");
    }
}
