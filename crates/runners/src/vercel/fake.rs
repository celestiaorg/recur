//! A server written from the API's description, which refuses what that does not allow. `Hosts`
//! may put real hosts behind its boxes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt as _;

use super::*;

pub const TOKEN: &str = "vercel-secret-token";

#[derive(Default)]
pub struct Boxed {
    pub body: Value,
    pub sessions: u32,
    pub status: &'static str,
    /// Polls until `stopping` is over.
    pub stopping: u32,
    pub snapshot: Option<String>,
    pub until: u64,
    pub files: BTreeMap<String, Vec<u8>>,
    pub installed: bool,
    pub started: bool,
    /// Its host took an identity.
    pub someones: bool,
    /// Where its host is, when it is a real one.
    pub url: String,
    /// What a live check has listen in it.
    pub server: String,
}

pub enum Fault {
    /// Answered instead.
    Status(u16, &'static str, Option<&'static str>),
    /// The connection ends before anything happened.
    Before,
    /// It happens, and the answer is lost.
    After,
    /// It happens after a while.
    Late(Duration),
}

#[derive(Default)]
pub struct Cloud {
    pub boxes: BTreeMap<String, Boxed>,
    pub snapshots: BTreeMap<String, &'static str>,
    /// Of sandboxes that were deleted.
    left: BTreeMap<String, String>,
    /// `METHOD path-part`, in the order they come.
    pub(super) faults: VecDeque<(&'static str, Fault)>,
    pub log: Vec<String>,
    next: u32,
    /// What a plan allows a session.
    pub cap: u64,
    hosts: Option<Arc<dyn Hosts>>,
    todo: Vec<Todo>,
}

/// What runs in the boxes.
pub trait Hosts: Send + Sync {
    /// Its host starts. Returns where it is reached.
    fn up(&self, name: &str, identity: Option<Vec<u8>>, quiet: bool) -> String;
    fn down(&self, name: &str, deleted: bool);
}

enum Todo {
    Up(String, Option<Vec<u8>>, bool),
    Down(String, bool),
}

#[derive(Clone)]
pub struct Fake {
    pub state: Arc<Mutex<Cloud>>,
    pub base: String,
}

pub fn now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_millis() as u64
}

type Answer = (u16, Value);

fn error(code: u16, name: &str, message: &str) -> Answer {
    (
        code,
        json!({ "error": { "code": name, "message": message } }),
    )
}

impl Fake {
    pub async fn start() -> Self {
        Self::with(None).await
    }

    pub async fn with(hosts: Option<Arc<dyn Hosts>>) -> Self {
        let state = Arc::new(Mutex::new(Cloud {
            cap: 45 * 60_000,
            hosts,
            ..Cloud::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (at, shared) = (base.clone(), Arc::clone(&state));
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (state, at) = (Arc::clone(&shared), at.clone());
                tokio::spawn(async move {
                    let serve = hyper::service::service_fn(move |req| {
                        handle(Arc::clone(&state), at.clone(), req)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), serve)
                        .with_upgrades()
                        .await;
                });
            }
        });
        Self { state, base }
    }

    pub fn driver(&self) -> Vercel {
        self.driver_of(TOKEN, "mgr1")
    }

    pub fn driver_of(&self, token: &str, manager: &str) -> Vercel {
        let mut v = Vercel::new(Secret::new(token), "team_1", "prj_1", manager).unwrap();
        v.base.clone_from(&self.base);
        v
    }

    pub fn fault(&self, at: &'static str, f: Fault) {
        self.state.lock().faults.push_back((at, f));
    }

    pub fn count(&self, what: &str) -> usize {
        let s = self.state.lock();
        s.log.iter().filter(|l| l.starts_with(what)).count()
    }
}

async fn handle(
    state: Arc<Mutex<Cloud>>,
    base: String,
    req: Request<Incoming>,
) -> std::result::Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>> {
    let mut req = req;
    if req.uri().path() == "/ws" {
        return Ok(socket(&state, &mut req));
    }
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let query: BTreeMap<String, String> =
        url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let body = body.collect().await?.to_bytes();
    let answer = |code: u16, kind: &str, body: Vec<u8>| {
        Response::builder()
            .status(code)
            .header("content-type", kind)
            .body(Full::new(Bytes::from(body)))
            .unwrap()
    };
    let at = format!("{} {path}", parts.method);
    if path == "/health" {
        let up = state.lock().boxes.values().any(|b| b.started);
        let body = json!({ "product": "recur", "protocol": 1 }).to_string();
        return Ok(answer(
            if up { 200 } else { 502 },
            "application/json",
            body.into(),
        ));
    }
    let fault = {
        let mut s = state.lock();
        s.log.push(at.clone());
        let hit = |f: &(&str, Fault)| {
            let (method, part) = f.0.split_once(' ').unwrap();
            at.starts_with(method) && at.contains(part)
        };
        match s.faults.front().is_some_and(hit) {
            true => s.faults.pop_front().map(|f| f.1),
            false => None,
        }
    };
    match &fault {
        Some(Fault::Status(code, name, retry)) => {
            let body = error(*code, name, "on purpose").1.to_string();
            let mut res = answer(*code, "application/json", body.into());
            if let Some(r) = retry {
                res.headers_mut().insert("retry-after", r.parse()?);
            }
            return Ok(res);
        }
        Some(Fault::Before) => return Err("cut".into()),
        Some(Fault::Late(d)) => tokio::time::sleep(*d).await,
        _ => {}
    }
    let auth = parts.headers.get("authorization").map(|v| v.as_bytes());
    if auth != Some(format!("Bearer {TOKEN}").as_bytes()) {
        let (code, body) = error(403, "forbidden", "Not authorized");
        return Ok(answer(code, "application/json", body.to_string().into()));
    }
    assert_eq!(query.get("teamId").map(String::as_str), Some("team_1"));
    let kind = parts
        .headers
        .get("content-type")
        .map(|v| v.to_str().unwrap());
    let out = {
        let mut s = state.lock();
        if path.ends_with("/cmd") {
            let body: Value = serde_json::from_slice(&body)?;
            let text = s.command(&path, &body);
            answer(text.0, "application/x-ndjson", text.1.into_bytes())
        } else if path.ends_with("/fs/write") {
            assert_eq!(kind, Some("application/gzip"));
            let (code, v) = s.write(&path, &body);
            answer(code, "application/json", v.to_string().into())
        } else {
            let body = match body.is_empty() {
                true => Value::Null,
                false => serde_json::from_slice(&body)?,
            };
            let (code, v) = s.route(parts.method.as_str(), &path, &query, &body, &base);
            answer(code, "application/json", v.to_string().into())
        }
    };
    let (hosts, todo) = {
        let mut s = state.lock();
        (s.hosts.clone(), std::mem::take(&mut s.todo))
    };
    if let Some(hosts) = hosts {
        tokio::task::spawn_blocking(move || {
            for t in todo {
                match t {
                    Todo::Up(name, identity, quiet) => {
                        let url = hosts.up(&name, identity, quiet);
                        if let Some(b) = state.lock().boxes.get_mut(&name) {
                            b.url = url;
                        }
                    }
                    Todo::Down(name, deleted) => hosts.down(&name, deleted),
                }
            }
        })
        .await?;
    }
    match fault {
        Some(Fault::After) => Err("cut".into()),
        _ => Ok(out),
    }
}

/// A WebSocket that says one frame, when one listens where the port's URL reaches.
fn socket(state: &Mutex<Cloud>, req: &mut Request<Incoming>) -> Response<Full<Bytes>> {
    let up = state.lock().boxes.values().any(|b| b.server == "0.0.0.0");
    if !up {
        let bad = Response::builder().status(502).body(Full::default());
        return bad.unwrap();
    }
    let upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        let mut io = TokioIo::new(upgrade.await.unwrap());
        let _ = io.write_all(b"\x81\x05recur").await;
        let _ = io.shutdown().await;
    });
    let res = Response::builder()
        .status(101)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket");
    res.body(Full::default()).unwrap()
}

fn only(body: &Value, known: &[&str]) {
    for k in body.as_object().unwrap().keys() {
        assert!(known.contains(&&**k), "{k} is not of this body");
    }
}

/// The two forms a policy has, and no others.
pub(super) fn check_policy(p: &Value) {
    only(p, &["mode", "allow", "subnets"]);
    if let Some(m) = p["mode"].as_str() {
        assert!(["allow-all", "deny-all"].contains(&m));
    }
    for (domain, rules) in p["allow"].as_object().into_iter().flatten() {
        assert!(!domain.is_empty());
        for r in rules.as_array().unwrap() {
            only(r, &["match", "transform", "forwardURL", "response"]);
            let actions = ["transform", "response"].iter();
            assert_eq!(actions.filter(|a| r.get(**a).is_some()).count(), 1);
        }
    }
}

impl Cloud {
    fn of_session(&mut self, path: &str) -> Option<(String, bool)> {
        let id = path.split('/').nth(4)?.to_owned();
        let (name, n) = id.strip_prefix("sbx_")?.rsplit_once('_')?;
        let b = self.boxes.get(name)?;
        let live = b.sessions.to_string() == n && b.status == "running";
        Some((name.to_owned(), live))
    }

    fn view(&self, name: &str, base: &str) -> Value {
        let b = &self.boxes[name];
        let mut sandbox = json!({
            "name": name, "status": b.status, "tags": b.body["tags"],
            "currentSessionId": format!("sbx_{name}_{}", b.sessions), "persistent": true,
        });
        if let Some(s) = &b.snapshot {
            sandbox["currentSnapshotId"] = s.as_str().into();
        }
        if b.status == "running" {
            sandbox["expiresAt"] = b.until.into();
        }
        json!({
            "sandbox": sandbox,
            "session": {
                "id": format!("sbx_{name}_{}", b.sessions), "status": b.status,
                "startedAt": b.until.saturating_sub(b.body["timeout"].as_u64().unwrap()),
                "timeout": b.body["timeout"],
            },
            "routes": [
                { "port": 1, "url": "https://wrong", "subdomain": "x" },
                { "port": PORT, "url": if b.url.is_empty() { base } else { &b.url }, "subdomain": "y" },
            ],
        })
    }

    fn run(&mut self, name: &str) {
        let b = self.boxes.get_mut(name).unwrap();
        b.sessions += 1;
        b.status = "running";
        b.started = false;
        b.until = now() + b.body["timeout"].as_u64().unwrap();
    }

    pub(super) fn stop(&mut self, name: &str) {
        let b = self.boxes.get_mut(name).unwrap();
        if let Some(old) = b.snapshot.take() {
            // Only those of its own go.
            if self.snapshots.get(&old) == Some(&"automatic") {
                self.snapshots.remove(&old);
            }
        }
        self.next += 1;
        let id = format!("snap_{:028}", self.next);
        self.snapshots.insert(id.clone(), "automatic");
        b.snapshot = Some(id);
        (b.status, b.stopping, b.started) = ("stopping", 2, false);
        (b.url, b.server) = (String::new(), String::new());
        self.todo.push(Todo::Down(name.to_owned(), false));
    }

    fn route(
        &mut self,
        method: &str,
        path: &str,
        query: &BTreeMap<String, String>,
        body: &Value,
        base: &str,
    ) -> Answer {
        let gone = || error(410, "sandbox_stopped", "the session is stopped");
        let parts: Vec<&str> = path.split('/').skip(1).collect();
        if let ["v2" | "v3", "sandboxes", "sessions", _, action] = parts[..] {
            let Some((name, live)) = self.of_session(path) else {
                return error(404, "not_found", "no session");
            };
            if !live {
                return gone();
            }
            let (cap, b) = (self.cap, self.boxes.get_mut(&name).unwrap());
            match (method, action) {
                ("POST", "stop") => {
                    assert!(body.is_null());
                    self.stop(&name);
                }
                ("POST", "extend-timeout") => {
                    only(body, &["duration"]);
                    let d = body["duration"].as_u64().unwrap();
                    assert!(d >= 1000);
                    let total = b.body["timeout"].as_u64().unwrap() + d;
                    if total > cap {
                        return error(400, "bad_request", "the timeout exceeds your plan");
                    }
                    b.body["timeout"] = total.into();
                    b.until += d;
                }
                ("POST", "network-policy") => {
                    check_policy(body);
                    let opens = body["mode"] == "allow-all";
                    assert!(!(b.someones && opens), "opened with someone's data in it");
                    b.body["networkPolicy"] = body.clone();
                }
                ("POST", "snapshot") if parts[0] == "v3" => {
                    only(body, &["expiration"]);
                    assert!(
                        !b.files.contains_key(".recur-identity"),
                        "an identity in a snapshot"
                    );
                    self.stop(&name);
                    let id = self.boxes[&name].snapshot.clone().unwrap();
                    self.snapshots.insert(id.clone(), "manual");
                    return (
                        201,
                        json!({ "snapshot": { "id": id, "status": "created" } }),
                    );
                }
                _ => return error(404, "not_found", path),
            }
            return (200, self.view(&name, base));
        }
        match (method, &parts[..]) {
            ("POST", ["v4", "sandboxes"]) => {
                only(
                    body,
                    &[
                        "name",
                        "projectId",
                        "ports",
                        "timeout",
                        "resources",
                        "persistent",
                        "snapshotExpiration",
                        "keepLastSnapshots",
                        "networkPolicy",
                        "env",
                        "tags",
                        "region",
                        "image",
                        "source",
                    ],
                );
                check_policy(&body["networkPolicy"]);
                let vcpus = body["resources"]["vcpus"].as_u64().unwrap();
                assert!(vcpus == 1 || vcpus.is_multiple_of(2));
                assert_eq!(body["resources"]["memory"], vcpus * 2048);
                assert!(body["tags"].as_object().unwrap().len() <= 5);
                assert!(body["image"].is_string() ^ body["source"].is_object());
                let name = body["name"].as_str().unwrap().to_owned();
                if self.boxes.contains_key(&name) {
                    return error(409, "conflict", "the name is taken");
                }
                if body["timeout"].as_u64().unwrap() > self.cap {
                    return error(400, "bad_request", "the timeout exceeds your plan");
                }
                let mut b = Boxed {
                    body: body.clone(),
                    ..Boxed::default()
                };
                if let Some(s) = body["source"]["snapshotId"].as_str() {
                    if !self.snapshots.contains_key(s) {
                        return error(410, "snapshot_not_found", "no snapshot");
                    }
                    b.installed = true;
                    b.snapshot = Some(s.to_owned());
                }
                self.boxes.insert(name.clone(), b);
                self.run(&name);
                (200, self.view(&name, base))
            }
            ("GET", ["v2", "sandboxes"]) => {
                assert_eq!(query["project"], "prj_1");
                let (key, value) = query["tags"].split_once(':').unwrap();
                let all: Vec<&String> = self
                    .boxes
                    .iter()
                    .filter(|(_, b)| b.body["tags"][key] == value)
                    .map(|(n, _)| n)
                    .collect();
                let from: usize = query.get("cursor").map_or(0, |c| c.parse().unwrap());
                // Pages of two, and one row twice.
                let page: Vec<Value> = all
                    .iter()
                    .skip(from)
                    .take(3)
                    .map(|n| self.view(n, base)["sandbox"].clone())
                    .collect();
                let next = (from + 2 < all.len()).then(|| (from + 2).to_string());
                (
                    200,
                    json!({ "sandboxes": page, "pagination": { "count": 2, "next": next } }),
                )
            }
            ("GET", ["v2", "sandboxes", "snapshots"]) => {
                let b = self.boxes.get(&query["name"]);
                let own = b.and_then(|b| b.snapshot.clone());
                let own = own.or_else(|| self.left.get(&query["name"]).cloned());
                let list: Vec<Value> = own
                    .into_iter()
                    .filter_map(|s| {
                        let how = self.snapshots.get(&s)?;
                        Some(json!({ "id": s, "creationMethod": how }))
                    })
                    .collect();
                (
                    200,
                    json!({ "snapshots": list, "pagination": { "count": 1, "next": null } }),
                )
            }
            ("DELETE", ["v2", "sandboxes", "snapshots", id]) => match self.snapshots.remove(*id) {
                Some(_) => (200, json!({})),
                None => error(404, "not_found", "no snapshot"),
            },
            (m, ["v2", "sandboxes", name]) => {
                let name = (*name).to_owned();
                assert_eq!(query["projectId"], "prj_1");
                let Some(b) = self.boxes.get_mut(&name) else {
                    return error(404, "not_found", "no sandbox");
                };
                if b.status == "stopping" {
                    if b.stopping == 0 {
                        b.status = "stopped";
                    } else {
                        b.stopping -= 1;
                    }
                }
                if b.status == "running" && b.until < now() {
                    self.stop(&name);
                }
                match m {
                    "GET" => {
                        let b = &self.boxes[&name];
                        if query.get("resume").is_some_and(|r| r == "true") {
                            match b.status {
                                "stopping" => {
                                    return error(422, "sandbox_stopping", "it is stopping");
                                }
                                "stopped"
                                    if b.snapshot
                                        .as_ref()
                                        .is_none_or(|s| !self.snapshots.contains_key(s)) =>
                                {
                                    return error(410, "snapshot_not_found", "it expired");
                                }
                                "stopped" => self.run(&name),
                                _ => {}
                            }
                        }
                    }
                    "PATCH" => {
                        only(body, &["timeout", "networkPolicy"]);
                        let b = self.boxes.get_mut(&name).unwrap();
                        for (k, v) in body.as_object().unwrap() {
                            b.body[k] = v.clone();
                        }
                    }
                    "DELETE" => {
                        assert!(!query.contains_key("deleteOrphanSnapshots"));
                        let seen = self.view(&name, base);
                        if let Some(s) = self.boxes.remove(&name).and_then(|b| b.snapshot) {
                            self.left.insert(name.clone(), s);
                        }
                        self.todo.push(Todo::Down(name, true));
                        return (200, seen);
                    }
                    _ => return error(404, "not_found", path),
                }
                (200, self.view(&name, base))
            }
            _ => error(404, "not_found", path),
        }
    }

    fn write(&mut self, path: &str, body: &[u8]) -> Answer {
        let Some((name, true)) = self.of_session(path) else {
            return error(410, "sandbox_stopped", "the session is stopped");
        };
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tgz");
        std::fs::write(&archive, body).unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let tar = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&out)
            .status();
        assert!(tar.unwrap().success());
        let b = self.boxes.get_mut(&name).unwrap();
        for f in std::fs::read_dir(out.join(".recur-put")).unwrap() {
            let f = f.unwrap();
            let key = format!("put/{}", f.file_name().to_string_lossy());
            b.files.insert(key, std::fs::read(f.path()).unwrap());
        }
        (200, json!({}))
    }

    /// The commands provisioning runs, known by what is in them.
    fn command(&mut self, path: &str, body: &Value) -> (u16, String) {
        only(
            body,
            &["command", "args", "sudo", "wait", "logs", "timeout"],
        );
        assert!(body["timeout"].as_u64().unwrap() <= 18_000_000);
        let Some((name, true)) = self.of_session(path) else {
            let (code, body) = error(410, "sandbox_stopped", "the session is stopped");
            return (code, body.to_string());
        };
        assert_eq!(
            (&body["command"], &body["args"][0]),
            (&json!("/bin/sh"), &json!("-c"))
        );
        let script = body["args"][1].as_str().unwrap().to_owned();
        let root = body["sudo"] == true;
        let b = self.boxes.get_mut(&name).unwrap();
        let open = b.body["networkPolicy"]["mode"] == "allow-all";
        let (mut code, mut said) = (0, String::new());
        if script.contains("apt-get install") {
            assert!(
                root && (open || b.someones),
                "packages need root and the network"
            );
        } else if script.contains("chown -R --reference") {
            assert!(root);
        } else if script.contains(".recur-put") {
            assert!(!root);
            for (i, line) in script
                .lines()
                .filter(|l| l.starts_with("path="))
                .enumerate()
            {
                let to = line
                    .trim_start_matches("path=")
                    .trim_matches('\'')
                    .to_owned();
                let from = b.files.remove(&format!("put/{i}")).expect("a file");
                b.files.insert(to, from);
            }
        } else if script.contains("tar -xzf .recur-host.tar.gz") {
            assert!(b.files.remove(".recur-host.tar.gz").is_some());
            b.installed = true;
        } else if script.contains("rm -rf \"$data\"") {
            b.files.remove(".recur-identity");
        } else if script.contains("/tmp/ws.js") {
            let addr = script.lines().next().unwrap();
            b.server = addr.trim_start_matches("addr=").to_owned();
        } else if script.starts_with("command -v git") {
            said = "/usr/bin/git".into();
        } else if script.contains("setsid") {
            assert!(!open, "the host starts behind its rule");
            let identity = b.files.remove(".recur-identity");
            if !b.started {
                let quiet = script.contains("RECUR_SANDBOX_QUIET=1");
                self.todo.push(Todo::Up(name, identity, quiet));
            }
            (b.started, b.someones) = (true, true);
        } else if script.contains("remote.json") {
            code = i32::from(!b.someones);
        } else if script.contains("--version") {
            code = i32::from(!b.installed);
        } else if script.contains("host stop") {
            b.started = false;
            self.todo.push(Todo::Down(name, false));
        } else if script.starts_with("id -un") {
            said = if root {
                "root\n/root"
            } else {
                "vercel-sandbox\n/home/vercel-sandbox"
            }
            .into();
        } else if script.contains("stat -c '%U %a' recur-live") {
            said = "vercel-sandbox 600".into();
        } else if script.contains("apt-cache") {
            said = "2.50".into();
        } else if script == "cat recur-live" {
            said = String::from_utf8_lossy(&b.files["recur-live"]).into_owned();
        } else if script == "two streams" {
            (code, said) = (3, "outerr".into());
        } else {
            (code, said) = (1, format!("unexpected: {script}"));
        }
        let command = |exit: Value| {
            json!({ "command": { "id": "cmd_1", "exitCode": exit, "name": "/bin/sh" } }).to_string()
        };
        let mut lines = vec![command(Value::Null)];
        for (i, part) in said.as_bytes().chunks(3).enumerate() {
            let stream = if i == 0 { "stdout" } else { "stderr" };
            let data = String::from_utf8_lossy(part);
            lines.push(json!({ "stream": stream, "data": data }).to_string());
        }
        lines.push(command(code.into()));
        (200, lines.join("\n") + "\n")
    }
}
