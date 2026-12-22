//! Sandboxes for real: a Manager process, the Docker engine of this machine, and a model beside
//! the Manager, which its model proxy reaches for the boxes' agents. Everything carries the
//! Manager's label and is deleted at the end.
//!
//! `RECUR_TEST_SANDBOXES=<dir>` has `linux-<arch>/{recur-host,recur-cli}` of the very version this
//! test is built as: set one `RECUR_VERSION=X.Y.Z+word` for both builds.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use recur_domain::{Project, WorkspaceStart};
use recur_platform::openipc::HostRequest;
use recur_services::api::{
    Sandbox, SandboxAction, SandboxLimits, SandboxNetwork, SandboxProfile, SandboxProvider,
    SandboxStart, SandboxState,
};
use serde_json::{Value, json};

use crate::desk::Desk;
use crate::host::Host;
use crate::net::Phone;

const MODEL: &str = include_str!("model.mjs");
/// The Manager's compatible endpoint: a name its model proxy takes to the mock.
const MOCK_URL: &str = "https://mock.recur.test/v1";

/// What signed each request the mock was sent: method, path, `Authorization`, account.
fn seen() -> Vec<String> {
    use std::io::{Read as _, Write as _};
    let mut tcp = std::net::TcpStream::connect("127.0.0.1:18080").expect("the mock");
    tcp.write_all(b"GET /seen HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("asked");
    let mut out = String::new();
    tcp.read_to_string(&mut out).expect("read");
    let body = out.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    serde_json::from_str(body).unwrap_or_default()
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("docker");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct Boxes {
    label: String,
    model: Child,
}

impl Boxes {
    /// The model is here: the boxes' agents reach it through their Manager.
    fn of(manager: &str) -> Self {
        let label = format!("label=build.recur.manager={manager}");
        let model = Command::new("node")
            .args(["--input-type=module", "-e", MODEL])
            .spawn()
            .expect("node");
        Self { label, model }
    }

    fn listed(label: &str, all: bool) -> Vec<String> {
        let mut args = vec!["ps", "--filter", label, "--format", "{{.Names}}"];
        args.extend(all.then_some("-a"));
        let names = docker(&args);
        let boxes = names.lines().filter(|n| n.contains("box"));
        boxes.map(str::to_owned).collect()
    }

    fn running(&self) -> Vec<String> {
        Self::listed(&self.label, false)
    }

    fn left(&self) -> String {
        let all = [
            docker(&["ps", "-aq", "--filter", &self.label]),
            docker(&["volume", "ls", "-q", "--filter", &self.label]),
            docker(&["network", "ls", "-q", "--filter", &self.label]),
        ];
        all.join("\n").trim().to_owned()
    }
}

impl Drop for Boxes {
    fn drop(&mut self) {
        let _ = self.model.kill();
        for (list, remove) in [
            (&["ps", "-aq"][..], &["rm", "-f", "-v"][..]),
            (&["volume", "ls", "-q"], &["volume", "rm", "-f"]),
            (&["network", "ls", "-q"], &["network", "rm"]),
            (&["image", "ls", "-q"], &["image", "rm", "-f"]),
        ] {
            let filter = ["--filter", &self.label];
            for id in docker(&[list, &filter].concat()).lines() {
                docker(&[remove, &[id]].concat());
            }
        }
    }
}

fn took(what: &str, from: Instant) {
    println!("TIME {what}: {:.1} s", from.elapsed().as_secs_f64());
}

async fn within<F: Future<Output = bool>>(secs: u64, what: &str, ok: impl Fn() -> F) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !ok().await {
        assert!(Instant::now() < end, "not in {secs} s: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn script(rounds: Value) -> String {
    format!("SCRIPT{rounds}END")
}

fn bash(command: &str) -> Value {
    json!([["call", "Bash", {"command": command, "description": "Run it"}]])
}

struct Lab {
    host: Host,
    addr: String,
    desk: Desk,
    project: Project,
    boxes: Boxes,
    provider: String,
    plain: String,
}

impl Lab {
    async fn new() -> Self {
        let artifacts = std::env::var("RECUR_TEST_SANDBOXES").expect("RECUR_TEST_SANDBOXES");
        let host = Host::start_with(|_| {
            let mut env = vec![
                ("RECUR_HOST_ARTIFACTS".into(), artifacts),
                (
                    "PATH".into(),
                    "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin".into(),
                ),
                // Every model host is the mock, whatever its name.
                (
                    "RECUR_TEST_MODEL_UPSTREAM".into(),
                    "http://127.0.0.1:18080".into(),
                ),
            ];
            // An engine that is not at /var/run/docker.sock (OrbStack without its admin link).
            env.extend(
                std::env::var("DOCKER_HOST")
                    .ok()
                    .map(|h| ("DOCKER_HOST".into(), h)),
            );
            env
        });
        Self::on(host).await
    }

    /// With a Manager that has this machine's logins and network.
    async fn signed_in() -> Self {
        let artifacts = std::env::var("RECUR_TEST_SANDBOXES").expect("RECUR_TEST_SANDBOXES");
        let host = Host::start_signed_in(vec![("RECUR_HOST_ARTIFACTS".into(), artifacts)]);
        Self::on(host).await
    }

    async fn on(mut host: Host) -> Self {
        let addr = host.listen();
        let desk = Desk::managing(&format!("ws://{addr}"), &host.code()).await;
        desk.connected().await;
        let status = host.ask(HostRequest::Status).expect("status").host;
        let id = status.expect("status")["machine"]
            .as_str()
            .map(str::to_owned);
        let boxes = Boxes::of(&id.expect("machine"));
        desk.use_model_at(MOCK_URL, true).await;
        let repo = host.repo("repo");
        let project = desk.project(&repo).await;
        let all = &desk.services.projects;
        within(30, "the project is listed", || async {
            let all = all.list_projects().await.expect("projects");
            all.iter().any(|p| p.id == project.id)
        })
        .await;
        let mut lab = Self {
            host,
            addr,
            desk,
            project,
            boxes,
            provider: String::new(),
            plain: String::new(),
        };
        let provider = lab.provider("Docker", "").await;
        let check = lab
            .desk
            .services
            .manager
            .check_sandbox_provider(&provider)
            .await;
        let check = check.expect("check");
        assert_eq!(check.error, "");
        println!("{check:?}");
        lab.plain = lab.profile("Plain", |_| {}).await;
        lab.provider = provider;
        lab
    }

    async fn provider(&self, name: &str, context: &str) -> String {
        let p = SandboxProvider {
            name: name.into(),
            context: context.into(),
            ..SandboxProvider::default()
        };
        let m = &self.desk.services.manager;
        m.save_sandbox_provider(&p, "").await.expect("provider")
    }

    async fn profile(&self, name: &str, f: impl FnOnce(&mut SandboxProfile)) -> String {
        let mut p = SandboxProfile {
            name: name.into(),
            memory_mb: 2048,
            run_min: 30,
            idle_min: 1,
            network: SandboxNetwork::Only,
            domains: vec!["registry.npmjs.org".into()],
            ..SandboxProfile::default()
        };
        f(&mut p);
        let m = &self.desk.services.manager;
        let saved = m.save_sandbox_profile(&p).await;
        saved.expect("profile")
    }

    async fn start(&self, profile: &str, text: &str) -> recur_services::Result<String> {
        self.start_at(&self.provider, profile, text).await
    }

    async fn start_at(
        &self,
        provider: &str,
        profile: &str,
        text: &str,
    ) -> recur_services::Result<String> {
        let start = SandboxStart {
            provider: provider.into(),
            profile: profile.into(),
            start: WorkspaceStart {
                project_id: self.project.id.clone(),
                base_branch: "main".into(),
                mode: "agent".into(),
                model: "mock/m1".into(),
                text: text.into(),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        self.desk.services.manager.start_sandbox(&start).await
    }

    fn sandbox(&self, id: &str) -> Option<Sandbox> {
        let all = self.desk.services.machines.sandboxes().boxes;
        all.into_iter().find(|b| b.workspace_id == id)
    }

    async fn becomes(&self, id: &str, secs: u64, what: &str, f: impl Fn(&Sandbox) -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let b = self.sandbox(id);
            if b.as_ref().is_some_and(&f) {
                return;
            }
            assert!(Instant::now() < end, "not {what}: {b:#?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn says(&self, id: &str, secs: u64, what: &str) {
        let w = &self.desk.services.workspaces;
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let items = w.workspace_chat_items(id, "PA").await;
            // Not the prompt, which may hold the words.
            if items
                .as_ref()
                .is_ok_and(|l| l.iter().any(|i| i.role != "user" && i.text.contains(what)))
            {
                return;
            }
            let said = items.map(|l| l.into_iter().map(|i| i.text).collect::<Vec<_>>());
            assert!(Instant::now() < end, "not in {secs} s: {what}: {said:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn act(&self, id: &str, action: SandboxAction) {
        let m = &self.desk.services.manager;
        let end = Instant::now() + Duration::from_secs(120);
        loop {
            match m.sandbox_action(id, action).await {
                // A box that went to sleep after its turn takes no action until it is asleep.
                Err(e) if e.message.contains("busy") && Instant::now() < end => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                r => return r.expect("action"),
            }
        }
    }
}

#[test]
#[ignore = "Docker and RECUR_TEST_SANDBOXES"]
fn a_laptop_is_closed_and_the_result_is_there() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let mut lab = Lab::new().await;
        // Everything is in the box before the laptop closes. The agent reaches its model through
        // the Manager, so its turn stops with it, and the box ends by itself.
        let t = Instant::now();
        let text = script(json!([
            [["call", "Bash", {"command": "echo made > made.txt", "description": "Make it"}]],
            [["text", "On it."], ["sleep", 15000], ["text", "Finished it."]],
        ]));
        let plain = lab.plain.clone();
        let id = lab.start(&plain, &text).await.expect("started");
        lab.becomes(&id, 900, "safe to close", |b| b.safe).await;
        took("cold (with the image's build the first time), safe to close", t);
        within(60, "the agent is in its turn", || async {
            seen().iter().any(|s| s == "sleeping")
        })
        .await;
        took("cold, its first words", t);
        assert_eq!(lab.boxes.running().len(), 1);
        lab.desk.die();
        lab.host.kill();
        let t = Instant::now();
        within(300, "the box ends by itself", || async { lab.boxes.running().is_empty() }).await;
        took("with the laptop closed, until the box had ended", t);
        // Open again: the result is read, by a box that only answers for a moment.
        let addr = lab.addr.clone();
        lab.host.restart(&addr);
        let t = Instant::now();
        lab.desk.relaunch().await;
        lab.becomes(&id, 120, "read", |b| !b.unsaved).await;
        took("open again, until what was there is here", t);
        lab.says(&id, 5, "is not connected").await;
        let items = lab.desk.items(&id).await;
        let finished = items
            .iter()
            .any(|i| i.role == "assistant" && i.text.contains("Finished it."));
        assert!(!finished, "{items:?}");
        within(60, "it sleeps again", || async { lab.boxes.running().is_empty() }).await;
        let w = lab.desk.services.workspaces.get_workspace(&id).await.expect("row");
        assert!(!w.branch.is_empty(), "{w:?}");

        // A message wakes it, once, and what was made is there.
        let t = Instant::now();
        let m = script(json!([bash("cat made.txt; curl -sS -m 8 https://example.com 2>&1 | tail -1; git log --oneline | wc -l"), ]));
        lab.desk.send(&id, &m).await.unwrap().expect("sent");
        took("a message to a sleeping one, accepted", t);
        lab.says(&id, 60, "Last:").await;
        took("a message to a sleeping one, answered", t);
        let items = lab.desk.items(&id).await;
        let last = items.iter().rev().find(|i| i.text.contains("Last:")).expect("last");
        println!("{}", last.text);
        assert!(last.text.contains("made"), "{}", last.text);
        assert!(last.text.contains("403"), "the network rule: {}", last.text);
        assert_eq!(lab.boxes.running().len(), 1);

        // A question waits through its sleep; the answer, from a phone, wakes it.
        let m = script(json!([[["call", "ask_user", {"question": "Which color?", "options": [{"text": "Red"}, {"text": "Blue"}]}]]]));
        lab.desk.send(&id, &m).await.unwrap().expect("sent");
        lab.becomes(&id, 60, "waiting", |b| b.state == SandboxState::NeedsYou).await;
        lab.becomes(&id, 240, "asleep with a question", |b| {
            b.state == SandboxState::NeedsYou && b.since == 0
        })
        .await;
        assert!(lab.boxes.running().is_empty());
        let mut phone = Phone::pair(&lab.addr, &lab.host.code_for("phone")).await;
        let inbox = phone.call("phone.inbox", json!({})).await.expect("inbox");
        let q = inbox["questions"][0]["id"].clone();
        let t = Instant::now();
        let answer = json!({"id": q, "choice": "Blue", "free_text": "", "attachments": []});
        phone.call("questions.answer_question", answer).await.expect("answered");
        lab.says(&id, 60, "Heard:").await;
        took("an answer to a sleeping one, gone on with", t);
        let items = lab.desk.items(&id).await;
        let heard: Vec<_> = items.iter().filter(|i| i.text.contains("Heard:")).collect();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].text.contains("Blue"), "{heard:?}");

        // Deleted: its save is read, and a message makes a new box from it.
        lab.act(&id, SandboxAction::Delete).await;
        lab.becomes(&id, 120, "deleted", |b| b.deleted).await;
        assert_eq!(lab.boxes.left(), "", "nothing is left of it");
        lab.says(&id, 5, "is not connected").await;
        let t = Instant::now();
        let m = script(json!([bash("cat made.txt; echo again")]));
        lab.desk.send(&id, &m).await.unwrap().expect("sent");
        within(60, "answered by the new box", || async {
            lab.desk.items(&id).await.iter().any(|i| i.text.contains("again") && i.text.contains("Last"))
        })
        .await;
        took("a message to a deleted one, answered by a new box", t);

        // Out of it, onto the Manager, and into another.
        let m = &lab.desk.services.manager;
        m.move_workspace(&id, &lab.desk.key, true).await.expect("out");
        within(120, "moved out", || async {
            lab.desk.services.machines.place(&id).as_ref() == Some(&lab.desk.key)
        })
        .await;
        within(120, "its box is gone", || async { lab.boxes.left().is_empty() }).await;
        let w = lab.desk.services.workspaces.get_workspace(&id).await.expect("row");
        let made = std::path::Path::new(&w.worktree_path).join("made.txt");
        assert_eq!(std::fs::read_to_string(made).expect("there"), "made\n");
        let t = Instant::now();
        let place = recur_services::api::sandbox_place(&lab.provider, &plain);
        m.move_workspace(&id, &place, true).await.expect("in");
        lab.becomes(&id, 180, "moved in", |b| b.safe && !b.moving_in).await;
        took("moved into a new box", t);
        let text = script(json!([bash("cat made.txt; echo inside")]));
        lab.desk.send(&id, &text).await.unwrap().expect("sent");
        within(60, "answered inside", || async {
            lab.desk.items(&id).await.iter().any(|i| i.text.contains("inside") && i.text.contains("Last"))
        })
        .await;
        lab.act(&id, SandboxAction::Delete).await;
        lab.becomes(&id, 120, "deleted", |b| b.deleted).await;
        assert_eq!(lab.boxes.left(), "");
    });
}

#[test]
#[ignore = "Docker and RECUR_TEST_SANDBOXES"]
fn prepared_two_profiles_limits_and_a_provider_that_is_down() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let lab = Lab::new().await;
        let m = lab.desk.services.manager.clone();
        let text = script(json!([[["text", "Here."]]]));
        let t = Instant::now();
        let cold = lab.start(&lab.plain, &text).await.expect("started");
        lab.becomes(&cold, 900, "safe", |b| b.safe).await;
        took("cold, safe to close", t);

        let t = Instant::now();
        m.prepare_sandbox(&lab.provider, &lab.project.id)
            .await
            .expect("preparing");
        let desk = &lab.desk;
        within(600, "prepared", || async {
            let set = desk
                .services
                .manager
                .sandbox_settings()
                .await
                .expect("settings");
            set.prepared
                .iter()
                .any(|p| p.at > 0 && p.now.is_empty() && p.error.is_empty())
        })
        .await;
        took("preparing", t);
        let t = Instant::now();
        let warm = lab.start(&lab.plain, &text).await.expect("started");
        lab.becomes(&warm, 120, "safe", |b| b.safe).await;
        took("prepared, safe to close", t);
        lab.says(&warm, 60, "Here.").await;
        took("prepared, its first words", t);

        // Two profiles, each by its own rule; a limit stops a third.
        let open = lab
            .profile("Open", |p| p.network = SandboxNetwork::Open)
            .await;
        m.set_sandbox_limits(&SandboxLimits {
            at_once: 3,
            month_hours: 0,
        })
        .await
        .expect("limits");
        let reach = script(json!([bash(
            "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com"
        )]));
        let t = Instant::now();
        let other = lab.start(&open, &reach).await.expect("started");
        lab.becomes(&other, 120, "safe", |b| b.safe).await;
        took("cold with the image there, safe to close", t);
        lab.says(&other, 60, "Last:").await;
        let said = lab.desk.items(&other).await;
        assert!(
            said.iter()
                .any(|i| i.text.contains("Last") && i.text.contains("200")),
            "{said:?}"
        );
        let full = lab
            .start(&lab.plain, &text)
            .await
            .expect_err("over the limit");
        println!("QUOTA {full}");

        // A provider that does not answer says so on the row, and the row can be put away.
        m.set_sandbox_limits(&SandboxLimits {
            at_once: 9,
            month_hours: 0,
        })
        .await
        .expect("limits");
        let nowhere = lab.provider("Nowhere", "recur-no-such-context").await;
        let check = m.check_sandbox_provider(&nowhere).await.expect("check");
        println!("DOWN {}", check.error);
        assert!(!check.error.is_empty());
        let lost = lab.profile("Lost", |_| {}).await;
        let bad = lab
            .start_at(&nowhere, &lost, &text)
            .await
            .expect("recorded");
        lab.becomes(&bad, 60, "failed", |b| b.state == SandboxState::Failed)
            .await;
        println!("ROW {}", lab.sandbox(&bad).expect("row").line(0));
        lab.act(&bad, SandboxAction::Cancel).await;
        within(30, "off the list", || async { lab.sandbox(&bad).is_none() }).await;

        for id in [&cold, &warm, &other] {
            lab.act(id, SandboxAction::Delete).await;
        }
        for id in [&cold, &warm, &other] {
            lab.becomes(id, 180, "deleted", |b| b.deleted).await;
        }
        m.delete_prepared_sandbox(&lab.provider, &lab.project.id)
            .await
            .expect("dropped");
        within(30, "nothing is left", || async {
            lab.boxes.left().is_empty()
        })
        .await;
    });
}

/// A PDF of one page that says `text`.
fn pdf(text: &str) -> Vec<u8> {
    let page = format!("BT /F1 24 Tf 72 720 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!("<< /Length {} >>\nstream\n{page}\nendstream", page.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut at = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        at.push(out.len());
        out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    let n = objects.len() + 1;
    out.extend(format!("xref\n0 {n}\n0000000000 65535 f \n").as_bytes());
    for a in at {
        out.extend(format!("{a:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

/// This machine's Claude Code and Codex tokens, by name. Read here to be looked for; never shown.
fn real_tokens() -> Vec<(&'static str, String)> {
    let claude = match cfg!(target_os = "macos") {
        true => {
            Command::new("/usr/bin/security")
                .args([
                    "find-generic-password",
                    "-s",
                    "Claude Code-credentials",
                    "-w",
                ])
                .output()
                .expect("security")
                .stdout
        }
        false => std::fs::read(
            std::env::home_dir()
                .unwrap()
                .join(".claude/.credentials.json"),
        )
        .expect("Claude Code's login"),
    };
    let claude: Value = serde_json::from_slice(&claude).expect("Claude Code's login");
    let codex = std::fs::read(std::env::home_dir().unwrap().join(".codex/auth.json"));
    let codex: Value = serde_json::from_slice(&codex.expect("Codex's login")).expect("auth.json");
    let text = |v: &Value| v.as_str().expect("a token").to_owned();
    let (c, x) = (&claude["claudeAiOauth"], &codex["tokens"]);
    vec![
        ("claude access", text(&c["accessToken"])),
        ("claude refresh", text(&c["refreshToken"])),
        ("codex access", text(&x["access_token"])),
        ("codex refresh", text(&x["refresh_token"])),
        ("codex id", text(&x["id_token"])),
    ]
}

/// What of `tokens`, or of the shape of any real login, is in `r`: names only. Any Claude OAuth
/// token, Cursor key or Google token that is not a stand-in counts, and so does any signed JWT,
/// which an OpenAI token and a Cursor session are.
fn real_in(mut r: impl std::io::Read, tokens: &[(&'static str, String)]) -> Vec<&'static str> {
    use regex::bytes::Regex;
    let mut looks: Vec<(&'static str, Regex)> = tokens
        .iter()
        .map(|(n, t)| (*n, Regex::new(&regex::escape(t)).unwrap()))
        .collect();
    looks.push((
        "claude shape",
        Regex::new(r"sk-ant-o[ar]t01-[A-Za-z0-9_-]{20,}").unwrap(),
    ));
    looks.push((
        "signed jwt",
        Regex::new(r"eyJhbGciOiJSUzI1NiIs[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{20,}").unwrap(),
    ));
    looks.push((
        "cursor shape",
        Regex::new(r"crsr_[A-Za-z0-9]{40,}").unwrap(),
    ));
    looks.push((
        "google shape",
        Regex::new(r"ya29\.[A-Za-z0-9_-]{20,}").unwrap(),
    ));
    looks.push((
        "google refresh shape",
        Regex::new(r"1//0[A-Za-z0-9_-]{20,}").unwrap(),
    ));
    let (mut hits, mut buf, mut chunk) = (Vec::new(), Vec::new(), vec![0; 4 << 20]);
    loop {
        let n = r.read(&mut chunk).expect("read");
        buf.extend_from_slice(&chunk[..n]);
        for (name, re) in &looks {
            // A real Google token is random, so it has capitals and digits; Claude Code's binary
            // has `ya29.` beside a run of lowercase names.
            let random = |b: &[u8]| {
                *name != "google shape"
                    || (b.iter().any(u8::is_ascii_uppercase) && b.iter().any(u8::is_ascii_digit))
            };
            let real = re.find_iter(&buf).any(|m| {
                let b = m.as_bytes();
                !b.windows(7).any(|w| w == b"standin") && random(&b[5..])
            });
            if real && !hits.contains(name) {
                hits.push(*name);
            }
        }
        if n == 0 {
            return hits;
        }
        let keep = buf.len().saturating_sub(16 << 10);
        buf.drain(..keep);
    }
}

/// What `docker <args>` writes, scanned as it comes.
fn real_in_docker(args: &[&str], tokens: &[(&'static str, String)]) -> Vec<&'static str> {
    let mut c = Command::new("docker")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("docker");
    let hits = real_in(c.stdout.take().expect("stdout"), tokens);
    assert!(c.wait().expect("docker").success(), "docker {args:?}");
    hits
}

/// Claude Code and Codex run in their boxes with their own tools, and their model requests are
/// signed by the Manager with this machine's logins. Spends a few Haiku requests and one small
/// Codex turn.
#[test]
#[ignore = "Docker, RECUR_TEST_SANDBOXES, and this machine's Claude Code and Codex logins"]
fn claude_and_codex_run_in_their_boxes_signed_by_the_manager() {
    let tokens = real_tokens();
    for (name, t) in &tokens {
        assert!(
            real_in(t.as_bytes(), &tokens).contains(name),
            "the scan finds {name}"
        );
    }
    let stand_in = b"sk-ant-oat01-standin-recur-0000000000000000000000000000000000";
    assert!(
        real_in(&stand_in[..], &tokens).is_empty(),
        "a stand-in is no login"
    );
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let lab = Lab::signed_in().await;
        let repo = lab.host.path("repo");
        std::fs::write(repo.join("doc.pdf"), pdf("The secret word is PERSIMMON.")).expect("pdf");
        crate::host::git(&repo, &["add", "."]);
        crate::host::git(&repo, &["commit", "-qm", "a pdf"]);
        let m = lab.desk.machine();
        let mut set = m.settings.get_settings().await.expect("settings");
        set.codex_chat_gpt_auth = true;
        m.settings.set_settings(&set).await.expect("saved");

        let start = |model: &str, text: &str, flags: &[(&str, &str)]| SandboxStart {
            provider: lab.provider.clone(),
            profile: lab.plain.clone(),
            start: WorkspaceStart {
                project_id: lab.project.id.clone(),
                base_branch: "main".into(),
                mode: "agent".into(),
                model: model.into(),
                flags: flags
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                text: text.into(),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        let manager = &lab.desk.services.manager;
        let t = Instant::now();
        let claude = "Use your tools. Read README.md. Read doc.pdf with the Read tool: it holds a \
                      secret word. Add a second line `edited in the box` to README.md with the \
                      Edit tool. Run `git diff --stat` with Bash. Answer in one line: the secret \
                      word, then the diff stat.";
        let claude = start("claude-code/haiku", claude, &[]);
        let claude = manager.start_sandbox(&claude).await.expect("Claude's box");
        lab.says(&claude, 600, "PERSIMMON").await;
        took("a Claude Code turn in a new box, answered", t);
        let t = Instant::now();
        let codex = "Run `uname -s; head -1 README.md; echo made > codex.txt; cat codex.txt` in \
                     the shell and answer with exactly its output.";
        let codex = start("codex/gpt-6-luna", codex, &[("effort", "low")]);
        let codex = manager.start_sandbox(&codex).await.expect("Codex's box");
        lab.says(&codex, 600, "hello from the host").await;
        took("a Codex turn in a new box, answered", t);
        for (id, want) in [
            (&claude, &["PERSIMMON", "README.md", "1 insertion"][..]),
            (&codex, &["Linux", "hello from the host", "made"]),
        ] {
            let items = lab.desk.items(id).await;
            let all: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
            let all = all.join("\n");
            println!("{all}");
            for w in want {
                assert!(all.contains(w), "{w}: {all}");
            }
        }

        // No real token in the boxes, their homes, or the Manager's logs.
        scan(&lab, &tokens, 2);
        for id in [&claude, &codex] {
            lab.act(id, SandboxAction::Delete).await;
            lab.becomes(id, 120, "deleted", |b| b.deleted).await;
        }
    });
}

/// This machine's Cursor key and session, and Antigravity's Google tokens, by name, with
/// Claude Code's and Codex's. Read here to be looked for; never shown.
fn all_real_tokens() -> (Vec<(&'static str, String)>, String) {
    let mut tokens = real_tokens();
    let home = std::env::home_dir().unwrap();
    let cursor = home.join("Library/Application Support/Recur/cursor-usage-auth.json");
    let cursor: Value =
        serde_json::from_slice(&std::fs::read(cursor).expect("Cursor's login")).expect("json");
    let text = |v: &Value| v.as_str().expect("a token").to_owned();
    let key = text(&cursor["apiKey"]);
    tokens.push(("cursor key", key.clone()));
    tokens.push(("cursor access", text(&cursor["accessToken"])));
    tokens.push(("cursor refresh", text(&cursor["refreshToken"])));
    let slot = |a: &str| {
        let out = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", "gemini", "-a", a, "-w"])
            .output()
            .expect("security");
        out.status.success().then_some(out.stdout)
    };
    let gemini = slot("antigravity-unified").or_else(|| slot("antigravity"));
    let gemini = String::from_utf8(gemini.expect("Antigravity's login")).expect("text");
    let gemini = gemini.trim().trim_start_matches("go-keyring-base64:");
    use base64::Engine as _;
    let gemini = base64::engine::general_purpose::STANDARD
        .decode(gemini)
        .expect("Antigravity's login");
    let gemini: Value = serde_json::from_slice(&gemini).expect("json");
    tokens.push(("google access", text(&gemini["token"]["access_token"])));
    tokens.push(("google refresh", text(&gemini["token"]["refresh_token"])));
    (tokens, key)
}

/// Cursor, OpenCode (on this machine's ChatGPT login, through Codex's) and Antigravity run in
/// their boxes with their own tools, and the Manager signs their model requests with this
/// machine's logins. Spends one small turn of each.
#[test]
#[ignore = "Docker, RECUR_TEST_SANDBOXES, and this machine's Cursor, Codex and Antigravity logins"]
fn cursor_opencode_and_antigravity_run_in_their_boxes_signed_by_the_manager() {
    let (tokens, cursor_key) = all_real_tokens();
    for (name, t) in &tokens {
        assert!(
            real_in(t.as_bytes(), &tokens).contains(name),
            "the scan finds {name}"
        );
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let lab = Lab::signed_in().await;
        let m = lab.desk.machine();
        let mut set = m.settings.get_settings().await.expect("settings");
        set.codex_chat_gpt_auth = true;
        set.cursor_api_key = cursor_key;
        m.settings.set_settings(&set).await.expect("saved");
        // The Cursor bridge is installed in the box from PyPI.
        let native = lab
            .profile("Native", |p| {
                p.domains
                    .extend(["pypi.org".into(), "files.pythonhosted.org".into()]);
            })
            .await;
        let ask = "Run `uname -s; head -1 README.md; echo made > made.txt; cat made.txt` in the \
                   shell with your own tool and answer with exactly its output.";
        let start = |model: &str| SandboxStart {
            provider: lab.provider.clone(),
            profile: native.clone(),
            start: WorkspaceStart {
                project_id: lab.project.id.clone(),
                base_branch: "main".into(),
                mode: "agent".into(),
                model: model.into(),
                text: ask.into(),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        let manager = &lab.desk.services.manager;
        let mut ids = Vec::new();
        for model in [
            "cursor/composer-2.5",
            "opencode/openai/gpt-6-luna",
            "antigravity/gemini-4-hydrogen-low",
        ] {
            let t = Instant::now();
            let id = manager.start_sandbox(&start(model)).await.expect(model);
            lab.says(&id, 900, "hello from the host").await;
            took(&format!("{model} in a new box, answered"), t);
            let items = lab.desk.items(&id).await;
            let all: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
            let all = all.join("\n");
            println!("{model}:\n{all}");
            for w in ["Linux", "hello from the host", "made"] {
                assert!(all.contains(w), "{model}: {w}: {all}");
            }
            ids.push(id);
        }
        scan(&lab, &tokens, 3);
        for id in &ids {
            lab.act(id, SandboxAction::Delete).await;
            lab.becomes(id, 120, "deleted", |b| b.deleted).await;
        }
    });
}

/// Antigravity reaches Recur's tools in its box: a review there files its finding. Spends one
/// small turn.
#[test]
#[ignore = "Docker, RECUR_TEST_SANDBOXES, and this machine's Antigravity login"]
fn an_antigravity_review_files_its_finding_from_its_box() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let lab = Lab::signed_in().await;
        let native = lab.profile("Native", |_| {}).await;
        let start = SandboxStart {
            provider: lab.provider.clone(),
            profile: native,
            start: WorkspaceStart {
                project_id: lab.project.id.clone(),
                base_branch: "main".into(),
                mode: "review".into(),
                model: "antigravity/gemini-4-hydrogen-low".into(),
                text: "Review README.md. File exactly one finding on it: line 1, severity low, \
                       message `Says too little`. Then answer with exactly: review over"
                    .into(),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        let manager = &lab.desk.services.manager;
        let id = manager.start_sandbox(&start).await.expect("started");
        lab.says(&id, 900, "review over").await;
        for i in lab.desk.items(&id).await {
            println!("{}: {} {}", i.role, i.tool, i.text);
        }
        let found = lab.desk.services.observatory.list_findings(&id).await;
        let found = found.expect("findings");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].file, "README.md");
        lab.act(&id, SandboxAction::Delete).await;
        lab.becomes(&id, 120, "deleted", |b| b.deleted).await;
    });
}

/// Recur's own loop runs in the box for a compatible endpoint and for ChatGPT, and the Manager
/// signs their requests with its key and its ChatGPT login (fake ones, at the mock).
#[test]
#[ignore = "Docker and RECUR_TEST_SANDBOXES"]
fn recurs_own_loop_runs_in_the_box_signed_by_the_manager() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let lab = Lab::new().await;
        let login = json!({"active": "acct-e2e", "accounts": [{
            "id": "acct-e2e", "email": "e2e@example.invalid", "subject": "s",
            "clientId": "app_EMoamEEZ73f0CkXaXp7hrann", "chatgptAccountId": "ws-e2e",
            "accessToken": "at-e2e-real-0123456789", "refreshToken": "rt-e2e-real-0123456789",
            "expiresAt": "2099-01-01T00:00:00Z",
        }]});
        std::fs::write(lab.host.path("data/chatgpt-auth.json"), login.to_string()).expect("login");
        let m = lab.desk.machine();
        let mut set = m.settings.get_settings().await.expect("settings");
        set.chat_gpt_account_id = "acct-e2e".into();
        set.chat_gpt_models = vec![recur_domain::CompatibleModel {
            id: "m1".into(),
            label: "M1".into(),
            context_window: 100_000,
            ..Default::default()
        }];
        m.settings.set_settings(&set).await.expect("saved");

        let t = Instant::now();
        let mock = lab
            .start(&lab.plain, &script(json!([bash("head -1 README.md")])))
            .await
            .expect("started");
        lab.says(&mock, 600, "hello from the host").await;
        took("a compatible endpoint's turn in a new box, answered", t);
        let start = SandboxStart {
            provider: lab.provider.clone(),
            profile: lab.plain.clone(),
            start: WorkspaceStart {
                project_id: lab.project.id.clone(),
                base_branch: "main".into(),
                mode: "agent".into(),
                model: "chatgpt/m1".into(),
                text: script(json!([[["text", "Signed by ChatGPT."]]])),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        let t = Instant::now();
        let chatgpt = lab.desk.services.manager.start_sandbox(&start).await;
        let chatgpt = chatgpt.expect("ChatGPT's box");
        lab.says(&chatgpt, 600, "Signed by ChatGPT.").await;
        took("a ChatGPT turn in a new box, answered", t);

        let seen = seen();
        println!("{seen:#?}");
        let signed = |what: &str| seen.iter().any(|s| s.contains(what));
        assert!(signed("/responses Bearer sk-mock -"), "{seen:?}");
        assert!(
            signed("POST /backend-api/codex/responses Bearer at-e2e-real-0123456789 ws-e2e"),
            "{seen:?}"
        );
        assert!(!signed("standin"), "no stand-in reached a model: {seen:?}");

        let tokens = [
            ("compatible key", "sk-mock".to_owned()),
            ("chatgpt access", "at-e2e-real-0123456789".to_owned()),
            ("chatgpt refresh", "rt-e2e-real-0123456789".to_owned()),
        ];
        scan(&lab, &tokens, 2);
        for id in [&mock, &chatgpt] {
            lab.act(id, SandboxAction::Delete).await;
            lab.becomes(id, 120, "deleted", |b| b.deleted).await;
        }
    });
}

/// No token of `tokens`, nor anything shaped like a real login, in the running boxes, their
/// homes or the Manager's logs; `at_least` boxes.
fn scan(lab: &Lab, tokens: &[(&'static str, String)], at_least: usize) {
    let boxes = lab.boxes.running();
    assert!(boxes.len() >= at_least, "{boxes:?}");
    for name in &boxes {
        let fs = real_in_docker(&["export", name], tokens);
        assert!(fs.is_empty(), "{name}: {fs:?}");
        let home = real_in_docker(&["cp", &format!("{name}:/home/recur"), "-"], tokens);
        assert!(home.is_empty(), "{name} home: {home:?}");
    }
    for f in files_in(&lab.host.path("data/logs")) {
        let logged = real_in(std::fs::File::open(&f).expect("log"), tokens);
        assert!(logged.is_empty(), "{}: {logged:?}", f.display());
    }
    println!(
        "SCAN {} boxes and the Manager's logs: no real token",
        boxes.len()
    );
}

fn files_in(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    all.map(|e| e.path()).filter(|p| p.is_file()).collect()
}
