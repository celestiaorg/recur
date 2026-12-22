//! A server written from E2B's API description and envd's, which refuses what they do not allow:
//! every request of the API and every answer is checked against `openapi.json`, `envd`'s files
//! against `envd.json`, and its messages against `process.proto`. One listener is the API, `envd`
//! and the sandboxes' ports, told apart by `E2b-Sandbox-Port` as E2B's `sandbox.<domain>` does.
//! `Hosts` may put real hosts behind its sandboxes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

pub use crate::vercel::fake::Hosts;

use super::*;

pub const KEY: &str = "e2b-secret-key";

#[derive(Default)]
pub struct Vm {
    pub template: String,
    /// `running` or `paused`.
    pub state: &'static str,
    pub metadata: Value,
    pub env: Value,
    pub network: Value,
    pub public: bool,
    pub auto_pause: bool,
    pub cpus: u32,
    pub memory_mb: u32,
    /// In Unix ms.
    pub until: u64,
    pub files: BTreeMap<String, Vec<u8>>,
    pub modes: BTreeMap<String, u32>,
    pub owners: BTreeMap<String, String>,
    /// What runs in it besides its host; a pause with memory keeps it.
    pub procs: Vec<&'static str>,
    pub pauses: u32,
    pub resumes: u32,
    /// Resumes from its disk alone.
    pub cold: u32,
    /// Its agent did not answer when it paused.
    pub unresponsive: bool,
    pub envd_token: String,
    pub traffic: String,
    pub installed: bool,
    pub started: bool,
    /// Its host took an identity.
    pub someones: bool,
    /// Where its host is, when it is a real one.
    pub url: String,
    /// What a live check has listen in it.
    pub server: String,
    /// Lists that still leave it out.
    pub unlisted: u32,
}

#[derive(Default)]
pub struct Template {
    pub id: String,
    pub names: Vec<String>,
    pub build: String,
    pub builds: u32,
    /// `waiting`, `building`, `ready` or `error`.
    pub status: &'static str,
    /// Looks until a build that runs is done.
    pub polls: u32,
    pub cpus: u32,
    pub memory_mb: u32,
    pub from: String,
    pub steps: Value,
    /// A snapshot's disk.
    pub files: BTreeMap<String, Vec<u8>>,
    pub installed: bool,
    pub ready_once: bool,
}

pub enum Fault {
    /// Answered instead, with a body of JSON.
    Status(u16, &'static str, Option<&'static str>),
    Before,
    After,
    Late(Duration),
    /// The next build fails at this step.
    Build(&'static str),
}

struct Pending {
    sid: String,
    root: bool,
    len: usize,
    stdin: Vec<u8>,
    done: Option<tokio::sync::oneshot::Sender<(Vec<u8>, bool)>>,
}

#[derive(Default)]
pub struct Cloud {
    pub sandboxes: BTreeMap<String, Vm>,
    pub templates: BTreeMap<String, Template>,
    pub(super) faults: VecDeque<(&'static str, Fault)>,
    pub log: Vec<String>,
    /// The longest run the plan allows, in seconds.
    pub cap: u64,
    /// Looks a build takes.
    pub build_polls: u32,
    /// It answers a call made again with its key as it answered it first.
    pub idempotent: bool,
    /// Lists that, as E2B's, still leave out a sandbox just made, and have one just killed.
    pub list_lag: u32,
    killed: Vec<(Value, u32)>,
    replays: HashMap<String, (u16, Value)>,
    pending: HashMap<u64, Pending>,
    fail_build: Option<&'static str>,
    next: u64,
    hosts: Option<Arc<dyn Hosts>>,
    todo: Vec<Todo>,
    at: String,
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

fn iso(ms: u64) -> String {
    let t = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap();
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

type Answer = (u16, Value);
type Body = UnsyncBoxBody<Bytes, Infallible>;
type Reply = std::result::Result<Response<Body>, Failed>;

fn error(code: u16, message: &str) -> Answer {
    (code, json!({ "code": code, "message": message }))
}

fn full(code: u16, kind: &str, body: impl Into<Bytes>) -> Response<Body> {
    Response::builder()
        .status(code)
        .header("content-type", kind)
        .body(Full::new(body.into()).boxed_unsync())
        .unwrap()
}

static API: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("openapi.json")).unwrap());
static ENVD_API: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("envd.json")).unwrap());

/// What a `$ref` points to in `doc`.
fn resolve<'a>(doc: &'a Value, v: &'a Value) -> &'a Value {
    match v["$ref"].as_str() {
        Some(r) => {
            let at = r.trim_start_matches("#/").split('/');
            resolve(doc, at.fold(doc, |v, k| &v[k]))
        }
        None => v,
    }
}

/// The operation of a request; there is none for what the description does not have.
fn operation<'a>(doc: &'a Value, method: &str, path: &str) -> &'a Value {
    let parts: Vec<&str> = path.split('/').collect();
    for (template, ops) in doc["paths"].as_object().unwrap() {
        let t: Vec<&str> = template.split('/').collect();
        let fits = t.len() == parts.len()
            && t.iter()
                .zip(&parts)
                .all(|(a, b)| (a.starts_with('{') && !b.is_empty()) || a == b);
        if fits && let Some(op) = ops.get(method.to_ascii_lowercase()) {
            return op;
        }
    }
    panic!("{method} {path} is not in the API");
}

fn check_request(doc: &Value, method: &str, path: &str, query: &[(String, String)], body: &Value) {
    let op = operation(doc, method, path);
    let params: Vec<&Value> = op["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| resolve(doc, p))
        .collect();
    for (k, _) in query {
        let known = params
            .iter()
            .any(|p| p["in"] == "query" && p["name"] == **k);
        assert!(known, "{method} {path} takes no {k}");
    }
    let schema = resolve(
        doc,
        &op["requestBody"]["content"]["application/json"]["schema"],
    );
    if let Some(given) = body.as_object() {
        let props = schema["properties"].as_object();
        let props = props.unwrap_or_else(|| panic!("{method} {path} takes no JSON"));
        for k in given.keys() {
            assert!(
                props.contains_key(k),
                "{method} {path}: {k} is not of its body"
            );
        }
        for k in schema["required"].as_array().into_iter().flatten() {
            let k = k.as_str().unwrap();
            assert!(given.contains_key(k), "{method} {path} needs {k}");
        }
    }
}

/// That an answer has what the description says it always has.
fn check_answer(doc: &Value, method: &str, path: &str, code: u16, body: &Value) {
    // Not in the description; the SDK's `deleteTemplate` takes it for "not there".
    if (method, code) == ("DELETE", 404) && path.starts_with("/templates/") {
        return;
    }
    let op = operation(doc, method, path);
    let res = resolve(doc, &op["responses"][code.to_string()]);
    assert!(res.is_object(), "{method} {path} does not answer {code}");
    let schema = resolve(doc, &res["content"]["application/json"]["schema"]);
    let (items, schema) = match schema["type"] == "array" {
        true => (
            body.as_array().cloned().unwrap_or_default(),
            resolve(doc, &schema["items"]),
        ),
        false => (vec![body.clone()], schema),
    };
    for given in items.iter().filter_map(Value::as_object) {
        for k in schema["required"].as_array().into_iter().flatten() {
            let k = k.as_str().unwrap();
            assert!(
                given.contains_key(k),
                "{method} {path} answers {k} ({code})"
            );
        }
    }
}

/// The fields of `process.proto`'s messages, by message: their JSON names and types.
static PROTO: LazyLock<HashMap<String, Vec<(String, String)>>> = LazyLock::new(|| {
    let mut out: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut open: Vec<String> = Vec::new();
    for line in include_str!("process.proto").lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("message ") {
            open.push(name.trim_end_matches('{').trim().to_owned());
        } else if line.starts_with("oneof ") || line.starts_with("enum ") {
            open.push(String::new());
        } else if line == "}" {
            open.pop();
        } else if let Some(m) = open.iter().rev().find(|m| !m.is_empty())
            && let Some((field, _)) = line.split_once(" = ")
        {
            let words: Vec<&str> = field
                .split_whitespace()
                .filter(|w| !["repeated", "optional"].contains(w))
                .collect();
            if let [kind @ .., name] = &words[..] {
                let camel = name.split('_').enumerate().map(|(i, p)| match i {
                    0 => p.to_owned(),
                    _ => p[..1].to_uppercase() + &p[1..],
                });
                let kind = kind.join(" ");
                let kind = kind.rsplit('.').next().unwrap_or_default().to_owned();
                out.entry(m.clone())
                    .or_default()
                    .push((camel.collect(), kind));
            }
        }
    }
    out
});

/// That a message has only fields of its type, and theirs too.
fn check_message(kind: &str, v: &Value) {
    let fields = &PROTO[kind];
    for (k, x) in v
        .as_object()
        .unwrap_or_else(|| panic!("{kind} is not an object"))
    {
        let (_, t) = fields
            .iter()
            .find(|(n, _)| n == k)
            .unwrap_or_else(|| panic!("{kind} has no field {k}"));
        let t = t.split_whitespace().last().unwrap();
        if PROTO.contains_key(t) {
            check_message(t, x);
        }
    }
}

impl Fake {
    pub async fn start() -> Self {
        Self::with(None).await
    }

    pub async fn with(hosts: Option<Arc<dyn Hosts>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap().to_string();
        let base = Template {
            id: "rki5dems9wqfm4r03t7g".into(),
            names: vec!["base".into()],
            build: "b0".into(),
            builds: 1,
            status: "ready",
            cpus: 2,
            memory_mb: 512,
            ready_once: true,
            ..Template::default()
        };
        let state = Arc::new(Mutex::new(Cloud {
            hosts,
            at: at.clone(),
            cap: 24 * 3600,
            build_polls: 2,
            idempotent: true,
            templates: BTreeMap::from([(base.id.clone(), base)]),
            ..Cloud::default()
        }));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    let serve =
                        hyper::service::service_fn(move |req| handle(Arc::clone(&state), req));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), serve)
                        .with_upgrades()
                        .await;
                });
            }
        });
        Self {
            state,
            base: format!("http://{at}"),
        }
    }

    pub fn driver(&self) -> E2b {
        self.driver_of(KEY, "mgr1")
    }

    /// As one of E2B's own, at this server.
    pub fn driver_of(&self, key: &str, manager: &str) -> E2b {
        let mut e = E2b::new(Secret::new(key), "", manager).unwrap();
        e.base.clone_from(&self.base);
        e.poll = Duration::from_millis(20);
        e
    }

    pub fn fault(&self, at: &'static str, f: Fault) {
        self.state.lock().faults.push_back((at, f));
    }

    pub fn count(&self, what: &str) -> usize {
        let s = self.state.lock();
        s.log.iter().filter(|l| l.starts_with(what)).count()
    }

    pub fn exactly(&self, what: &str) -> usize {
        let s = self.state.lock();
        s.log.iter().filter(|l| *l == what).count()
    }

    pub fn one(&self, f: impl FnOnce(&mut Vm)) {
        let mut st = self.state.lock();
        f(st.sandboxes.values_mut().next().expect("a sandbox"));
    }
}

async fn handle(state: Arc<Mutex<Cloud>>, req: Request<Incoming>) -> Reply {
    let path = req.uri().path().to_owned();
    let query: Vec<(String, String)> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let header = |k: &str| req.headers().get(k).map(|v| v.to_str().unwrap().to_owned());
    let port = header("e2b-sandbox-port");
    let at = format!("{} {path}", req.method());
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
        Some(Fault::Status(code, body, retry)) => {
            let mut res = full(*code, "application/json", *body);
            if let Some(r) = retry {
                res.headers_mut().insert("retry-after", r.parse()?);
            }
            return Ok(res);
        }
        Some(Fault::Before) => return Err("cut".into()),
        Some(Fault::Late(d)) => tokio::time::sleep(*d).await,
        Some(Fault::Build(step)) => state.lock().fail_build = Some(step),
        _ => {}
    }
    let out = match port.as_deref() {
        Some("49983") => envd(&state, req, &path, &query).await?,
        Some(p) => {
            assert_eq!(p, PORT.to_string());
            return port_of(&state, req).await;
        }
        None => api(&state, req, &path, &query).await?,
    };
    let (hosts, todo) = {
        let mut s = state.lock();
        (s.hosts.clone(), std::mem::take(&mut s.todo))
    };
    run_todo(&state, hosts, todo).await?;
    match fault {
        Some(Fault::After) => Err("cut".into()),
        _ => Ok(out),
    }
}

async fn run_todo(
    state: &Arc<Mutex<Cloud>>,
    hosts: Option<Arc<dyn Hosts>>,
    todo: Vec<Todo>,
) -> std::result::Result<(), tokio::task::JoinError> {
    let Some(hosts) = hosts else { return Ok(()) };
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        for t in todo {
            match t {
                Todo::Up(sid, identity, quiet) => {
                    let url = hosts.up(&sid, identity, quiet);
                    if let Some(b) = state.lock().sandboxes.get_mut(&sid) {
                        b.url = url;
                    }
                }
                Todo::Down(sid, deleted) => hosts.down(&sid, deleted),
            }
        }
    })
    .await
}

async fn api(
    state: &Arc<Mutex<Cloud>>,
    req: Request<Incoming>,
    path: &str,
    query: &[(String, String)],
) -> Reply {
    let method = req.method().as_str().to_owned();
    let key = req
        .headers()
        .get("x-api-key")
        .map(|v| v.as_bytes().to_vec());
    let once = req
        .headers()
        .get("idempotency-key")
        .map(|v| v.to_str().unwrap().to_owned());
    let body = req.into_body().collect().await?.to_bytes();
    let json: Value = match body.is_empty() {
        true => Value::Null,
        false => serde_json::from_slice(&body)?,
    };
    if key.as_deref() != Some(KEY.as_bytes()) {
        let (code, v) = error(
            401,
            "Invalid API key, please visit https://e2b.dev/docs to get your API key",
        );
        return Ok(full(code, "application/json", v.to_string()));
    }
    check_request(&API, &method, path, query, &json);
    if let Some(k) = &once {
        assert!(
            k.len() <= 255
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }
    let mut s = state.lock();
    let replay = once
        .filter(|_| s.idempotent)
        .map(|k| format!("{method} {path} {k}"));
    let (code, v, next) = match replay.as_ref().and_then(|k| s.replays.get(k)) {
        Some((code, v)) => (*code, v.clone(), None),
        None => s.route(&method, path, query, &json),
    };
    if let Some(k) = replay
        && code < 300
    {
        s.replays.insert(k, (code, v.clone()));
    }
    check_answer(&API, &method, path, code, &v);
    let mut res = match code {
        202 | 204 if v.is_null() => full(code, "application/json", ""),
        _ => full(code, "application/json", v.to_string()),
    };
    if let Some(n) = next {
        res.headers_mut().insert("x-next-token", n.parse()?);
    }
    Ok(res)
}

/// What `envd` answers: files, and the process RPC.
async fn envd(
    state: &Arc<Mutex<Cloud>>,
    req: Request<Incoming>,
    path: &str,
    query: &[(String, String)],
) -> Reply {
    let header = |k: &str| {
        req.headers()
            .get(k)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    };
    let sid = header("e2b-sandbox-id");
    let (token, auth, kind) = (
        header("x-access-token"),
        header("authorization"),
        header("content-type"),
    );
    let body = req.into_body().collect().await?.to_bytes();
    let user = auth
        .strip_prefix("Basic ")
        .and_then(|b| B64.decode(b).ok())
        .map(|b| String::from_utf8(b).unwrap())
        .and_then(|u| u.strip_suffix(':').map(str::to_owned))
        .expect("a user, and no password");
    assert!(["user", "root"].contains(&user.as_str()), "{user}");
    {
        let mut s = state.lock();
        s.look(&sid);
        match s.sandboxes.get(&sid) {
            None => return Ok(full(502, "text/plain", "no such sandbox")),
            Some(b) if b.state != "running" => return Ok(full(502, "text/plain", "paused")),
            Some(b) if b.envd_token != token => {
                let v = json!({ "code": 401, "message": "unauthorized access, please provide a valid access token" });
                return Ok(full(401, "application/json", v.to_string()));
            }
            _ => {}
        }
    }
    if path == "/files" {
        check_request(&ENVD_API, "POST", path, query, &Value::Null);
        assert_eq!(kind, "application/octet-stream");
        let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let to = q("path").expect("a path");
        assert_eq!(q("username").as_deref(), Some("user"));
        let mut s = state.lock();
        let b = s.sandboxes.get_mut(&sid).unwrap();
        b.files.insert(to.clone(), body.to_vec());
        b.modes.insert(to.clone(), 0o644);
        b.owners.insert(to.clone(), "user".into());
        let full_path = match to.starts_with('/') {
            true => to.clone(),
            false => format!("/home/user/{to}"),
        };
        let name = full_path.rsplit('/').next().unwrap_or_default();
        let v = json!([{ "path": full_path, "name": name, "type": "file" }]);
        check_answer(&ENVD_API, "POST", path, 200, &v);
        return Ok(full(200, "application/json", v.to_string()));
    }
    let method = path
        .strip_prefix("/process.Process/")
        .expect("a process RPC");
    match method {
        "Start" => {
            assert_eq!(kind, "application/connect+json");
            let mut buf = body.to_vec();
            let (flags, start) = unframe(&mut buf).expect("one message");
            assert!(flags == 0 && buf.is_empty());
            check_message("StartRequest", &start);
            assert_eq!(start["stdin"], true);
            assert_eq!(start["process"]["cmd"], "/bin/sh");
            let args = start["process"]["args"].as_array().unwrap();
            assert_eq!(args[0], "-c");
            let len: usize = args[1]
                .as_str()
                .unwrap()
                .split("count=")
                .nth(1)
                .and_then(|r| r.split(' ').next())
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(args[1], shell::run_stdin(len));
            let (done, input) = tokio::sync::oneshot::channel();
            let pid = {
                let mut s = state.lock();
                s.next += 1;
                let pid = 1000 + s.next;
                let p = Pending {
                    sid: sid.clone(),
                    root: user == "root",
                    len,
                    stdin: Vec::new(),
                    done: Some(done),
                };
                s.pending.insert(pid, p);
                pid
            };
            let (frames, body) = futures::channel::mpsc::unbounded::<
                std::result::Result<Frame<Bytes>, Infallible>,
            >();
            let send = move |flags: u8, v: Value| {
                let mut e = envelope(&v);
                e[0] = flags;
                let _ = frames.unbounded_send(Ok(Frame::data(Bytes::from(e))));
            };
            send(0, json!({ "event": { "start": { "pid": pid } } }));
            let state = Arc::clone(state);
            tokio::spawn(async move {
                let Ok((script, root)) = input.await else {
                    return;
                };
                let (code, out, err) = {
                    let script = String::from_utf8(script).unwrap();
                    state.lock().command(&sid, &script, root)
                };
                let (hosts, todo) = {
                    let mut s = state.lock();
                    (s.hosts.clone(), std::mem::take(&mut s.todo))
                };
                run_todo(&state, hosts, todo).await.unwrap();
                send(0, json!({ "event": { "keepalive": {} } }));
                for (k, text) in [("stdout", out), ("stderr", err)] {
                    for part in text.as_bytes().chunks(3) {
                        send(0, json!({ "event": { "data": { k: B64.encode(part) } } }));
                    }
                }
                let mut end = json!({ "exited": true, "status": format!("exit status {code}") });
                if code != 0 {
                    end["exitCode"] = code.into();
                }
                send(0, json!({ "event": { "end": end } }));
                send(2, json!({}));
            });
            let res = Response::builder()
                .status(200)
                .header("content-type", "application/connect+json")
                .body(StreamBody::new(body).boxed_unsync())
                .unwrap();
            Ok(res)
        }
        "SendInput" | "CloseStdin" => {
            assert!(kind.starts_with("application/json"));
            let v: Value = serde_json::from_slice(&body)?;
            check_message(&format!("{method}Request"), &v);
            let pid = v["process"]["pid"].as_u64().unwrap();
            let mut s = state.lock();
            let Some(p) = s.pending.get_mut(&pid) else {
                let e = json!({ "code": "not_found", "message": format!("process with pid {pid} not found") });
                return Ok(full(404, "application/json", e.to_string()));
            };
            assert_eq!(p.sid, sid);
            // As `dd` does: the script runs once all of it came, and a short one has ended
            // before its stdin is closed.
            if method == "SendInput" {
                let data = v["input"]["stdin"].as_str().unwrap();
                p.stdin.extend(B64.decode(data)?);
                assert!(p.stdin.len() <= p.len, "all of the script, and no more");
                if p.stdin.len() == p.len {
                    let mut p = s.pending.remove(&pid).unwrap();
                    if let Some(done) = p.done.take() {
                        let _ = done.send((p.stdin, p.root));
                    }
                }
            }
            Ok(full(200, "application/json", "{}"))
        }
        m => panic!("envd has no {m}"),
    }
}

/// The host's port of a sandbox: its real host, or what this server has in its place.
async fn port_of(state: &Arc<Mutex<Cloud>>, mut req: Request<Incoming>) -> Reply {
    let header = |k: &str| {
        req.headers()
            .get(k)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    };
    let (sid, token) = (header("e2b-sandbox-id"), header("e2b-traffic-access-token"));
    let to = {
        let mut s = state.lock();
        s.look(&sid);
        match s.sandboxes.get(&sid) {
            None => return Ok(full(502, "text/plain", "no such sandbox")),
            Some(b) if b.state != "running" => return Ok(full(502, "text/plain", "paused")),
            Some(b) if !b.public && b.traffic != token => {
                let v =
                    json!({ "code": 403, "message": "missing or invalid traffic access token" });
                return Ok(full(403, "application/json", v.to_string()));
            }
            Some(b) => (b.url.clone(), b.started, !b.server.is_empty()),
        }
    };
    let (url, started, server) = to;
    if !url.is_empty() {
        let to = url.replace("ws://", "").replace("http://", "");
        return pass(req, to.trim_end_matches('/')).await;
    }
    let path = req.uri().path().to_owned();
    if path == "/health" {
        let body = json!({ "product": "recur", "protocol": 1 }).to_string();
        return Ok(full(
            if started { 200 } else { 502 },
            "application/json",
            body,
        ));
    }
    if path == "/ws" && server {
        let key = header("sec-websocket-key");
        let upgrade = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            let mut io = TokioIo::new(upgrade.await.unwrap());
            let _ = io.write_all(b"\x82\x05recur").await;
            let _ = io.shutdown().await;
        });
        let res = Response::builder()
            .status(101)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header(
                "sec-websocket-accept",
                tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes()),
            );
        return Ok(res.body(Full::default().boxed_unsync()).unwrap());
    }
    Ok(full(502, "text/plain", "nothing listens on the port"))
}

/// A request sent on to a real host as it came, and its answer back; a WebSocket's both ways.
async fn pass(mut req: Request<Incoming>, to: &str) -> Reply {
    let mut tcp = tokio::net::TcpStream::connect(to).await?;
    let upgrade = req.headers().contains_key("upgrade");
    let mut head = format!(
        "{} {} HTTP/1.1\r\nhost: {to}\r\n",
        req.method(),
        req.uri().path_and_query().map_or("/", |p| p.as_str())
    );
    for (k, v) in req.headers() {
        let skip = k == "host" || k.as_str().starts_with("e2b-") || (!upgrade && k == "connection");
        if !skip {
            head += &format!("{k}: {}\r\n", v.to_str()?);
        }
    }
    if !upgrade {
        head += "connection: close\r\n";
    }
    let on = upgrade.then(|| hyper::upgrade::on(&mut req));
    let body = match upgrade {
        true => Bytes::new(),
        false => req.into_body().collect().await?.to_bytes(),
    };
    tcp.write_all(format!("{head}\r\n").as_bytes()).await?;
    tcp.write_all(&body).await?;
    let mut got = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = |got: &[u8]| got.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    // A WebSocket's head alone; anything else to its end, as the connection closes.
    let end = loop {
        let n = tcp.read(&mut chunk).await?;
        got.extend_from_slice(&chunk[..n]);
        match head_end(&got) {
            Some(i) if upgrade => break i,
            _ if n == 0 => break head_end(&got).ok_or("no head")?,
            _ => {}
        }
    };
    if !upgrade {
        let rest = got.split_off(end);
        let (status, headers) = parse_head(&got)?;
        let mut res = Response::builder().status(status);
        for (k, v) in headers {
            if !["connection", "transfer-encoding", "content-length"]
                .contains(&k.to_ascii_lowercase().as_str())
            {
                res = res.header(k, v);
            }
        }
        return Ok(res.body(Full::new(Bytes::from(rest)).boxed_unsync())?);
    }
    let rest = got.split_off(end);
    let (status, headers) = parse_head(&got)?;
    let mut res = Response::builder().status(status);
    for (k, v) in headers {
        res = res.header(k, v);
    }
    if status == 101 {
        let on = on.ok_or("no upgrade")?;
        tokio::spawn(async move {
            let Ok(up) = on.await else { return };
            let mut up = TokioIo::new(up);
            if !rest.is_empty() && up.write_all(&rest).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut up, &mut tcp).await;
        });
    }
    Ok(res.body(Full::default().boxed_unsync())?)
}

type Failed = Box<dyn std::error::Error + Send + Sync>;

fn parse_head(head: &[u8]) -> std::result::Result<(u16, Vec<(String, String)>), Failed> {
    let text = std::str::from_utf8(head)?;
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .ok_or("no status")?
        .parse()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Ok((status, headers))
}

/// Whether a list of allowed destinations has `host`.
fn allows(allow: &Value, host: &str) -> bool {
    allow
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|d| {
            d == host
                || d.strip_prefix("*.")
                    .is_some_and(|base| host.ends_with(&format!(".{base}")))
        })
}

/// What a sandbox's rule lets it reach.
fn reaches(network: &Value, host: &str) -> bool {
    let closed = network["denyOut"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|d| d == ALL);
    !closed || allows(&network["allowOut"], host)
}

impl Cloud {
    fn template(&self, name: &str) -> Option<&Template> {
        self.templates
            .values()
            .find(|t| t.id == name || t.names.iter().any(|n| n == name))
    }

    /// Looking at it is when time passes in the fake: one past its timeout pauses, or is killed.
    fn look(&mut self, sid: &str) {
        let Some(b) = self.sandboxes.get_mut(sid) else {
            return;
        };
        if b.state != "running" || b.until > now() {
            return;
        }
        match b.auto_pause {
            true => self.pause(sid),
            false => {
                self.sandboxes.remove(sid);
                self.todo.push(Todo::Down(sid.to_owned(), true));
            }
        }
    }

    fn pause(&mut self, sid: &str) {
        let b = self.sandboxes.get_mut(sid).unwrap();
        b.state = "paused";
        b.pauses += 1;
        b.url.clear();
        if b.started {
            self.todo.push(Todo::Down(sid.to_owned(), false));
        }
    }

    fn row(&self, sid: &str) -> Value {
        let b = &self.sandboxes[sid];
        json!({
            "templateID": b.template, "sandboxID": sid, "clientID": "6532622b",
            "startedAt": iso(now() - 60_000), "endAt": iso(b.until), "cpuCount": b.cpus,
            "memoryMB": b.memory_mb, "diskSizeMB": 10240, "metadata": b.metadata,
            "state": b.state, "envdVersion": "0.5.7", "pausedRetentionSeconds": null,
            "expiresAt": null, "envdUnresponsiveAtPause": b.unresponsive,
        })
    }

    fn made(&self, sid: &str) -> Value {
        let b = &self.sandboxes[sid];
        let mut v = json!({
            "templateID": b.template, "sandboxID": sid, "clientID": "6532622b",
            "envdVersion": "0.5.7", "envdAccessToken": b.envd_token, "domain": self.at,
            "cpuCount": b.cpus, "memoryMB": b.memory_mb,
        });
        if !b.public {
            v["trafficAccessToken"] = b.traffic.clone().into();
        }
        v
    }

    /// The answer, and the next page's token.
    fn route(
        &mut self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: &Value,
    ) -> (u16, Value, Option<String>) {
        let parts: Vec<&str> = path.split('/').skip(1).collect();
        let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        let one = |a: Answer| (a.0, a.1, None);
        match (method, &parts[..]) {
            ("GET", ["v2", "sandboxes"]) => {
                let filter: Vec<(String, String)> =
                    url::form_urlencoded::parse(q("metadata").unwrap_or_default().as_bytes())
                        .into_owned()
                        .collect();
                assert_eq!(q("state"), Some("running,paused"));
                let sids: Vec<String> = self.sandboxes.keys().cloned().collect();
                for sid in &sids {
                    self.look(sid);
                }
                let matches = |m: &Value| filter.iter().all(|(k, v)| m[k] == **v);
                let mut rows: Vec<Value> = self
                    .sandboxes
                    .iter()
                    .filter(|(_, b)| b.unlisted == 0 && matches(&b.metadata))
                    .map(|(sid, _)| self.row(sid))
                    .collect();
                let ghosts = self
                    .killed
                    .iter()
                    .filter(|(r, n)| *n > 0 && matches(&r["metadata"]));
                rows.extend(ghosts.map(|(r, _)| r.clone()));
                for b in self.sandboxes.values_mut() {
                    b.unlisted = b.unlisted.saturating_sub(1);
                }
                for (_, n) in &mut self.killed {
                    *n = n.saturating_sub(1);
                }
                let from: usize = q("nextToken").map_or(0, |c| c.parse().unwrap());
                // Pages of two, and one row twice.
                let page: Vec<Value> = rows.iter().skip(from).take(3).cloned().collect();
                let next = (from + 2 < rows.len()).then(|| (from + 2).to_string());
                (200, Value::Array(page), next)
            }
            ("POST", ["v2", "sandboxes"]) => one(self.create(body)),
            ("GET", ["sandboxes", sid]) => {
                self.look(sid);
                let Some(b) = self.sandboxes.get(*sid) else {
                    return one(error(
                        404,
                        &format!("sandbox \"{sid}\" doesn't exist or you don't have access to it"),
                    ));
                };
                let mut v = self.row(sid);
                v["envdAccessToken"] = b.envd_token.clone().into();
                v["domain"] = self.at.clone().into();
                v["network"] = b.network.clone();
                v["lifecycle"] = json!({ "autoResume": false, "onTimeout": if b.auto_pause { "pause" } else { "kill" } });
                if b.state == "paused" {
                    v["pauseMode"] = "full".into();
                }
                (200, v, None)
            }
            ("DELETE", ["sandboxes", sid]) => match self.sandboxes.contains_key(*sid) {
                true => {
                    self.killed.push((self.row(sid), self.list_lag));
                    self.sandboxes.remove(*sid);
                    self.todo.push(Todo::Down((*sid).to_owned(), true));
                    (204, Value::Null, None)
                }
                false => one(error(404, "sandbox not found")),
            },
            (_, ["sandboxes", sid, ..] | ["v2", "sandboxes", sid, ..])
                if !self.sandboxes.contains_key(*sid) =>
            {
                one(error(
                    404,
                    &format!("sandbox \"{sid}\" doesn't exist or you don't have access to it"),
                ))
            }
            ("POST", ["sandboxes", sid, "pause"]) => {
                self.look(sid);
                if self.sandboxes[*sid].state == "paused" {
                    return one(error(409, &format!("sandbox {sid} is already paused")));
                }
                self.pause(sid);
                (204, Value::Null, None)
            }
            ("POST", ["v2", "sandboxes", sid, "connect"]) => {
                self.look(sid);
                let secs = body["timeout"].as_u64().unwrap_or(300);
                if secs > self.cap {
                    return one(error(
                        400,
                        &format!("Timeout cannot be greater than {} hours", self.cap / 3600),
                    ));
                }
                let b = self.sandboxes.get_mut(*sid).unwrap();
                if b.state == "running" {
                    b.until = b.until.max(now() + secs * 1000);
                    return (200, self.made(sid), None);
                }
                let memory = body["memory"] != false;
                if b.unresponsive && memory {
                    let mut e = error(
                        409,
                        "the sandbox's snapshot was taken while its guest agent was not responding",
                    )
                    .1;
                    e["error_code"] = "sandbox_snapshot_guest_agent_unresponsive".into();
                    return (409, e, None);
                }
                (b.state, b.until, b.unresponsive) = ("running", now() + secs * 1000, false);
                b.resumes += 1;
                if !memory {
                    b.cold += 1;
                    b.procs.clear();
                    b.server.clear();
                    b.started = false;
                }
                if b.started {
                    self.todo.push(Todo::Up((*sid).to_owned(), None, false));
                }
                (201, self.made(sid), None)
            }
            ("POST", ["sandboxes", sid, "timeout"]) => {
                self.look(sid);
                // Its description has no 400: past the plan's longest run, it runs that long.
                let secs = body["timeout"].as_u64().unwrap().min(self.cap);
                let b = self.sandboxes.get_mut(*sid).unwrap();
                if b.state != "running" {
                    return one(error(404, "sandbox is not running"));
                }
                b.until = now() + secs * 1000;
                (204, Value::Null, None)
            }
            ("PUT", ["sandboxes", sid, "network"]) => {
                self.look(sid);
                if let Some(bad) = check_network(body) {
                    return one(bad);
                }
                let b = self.sandboxes.get_mut(*sid).unwrap();
                if b.state != "running" {
                    return one(error(409, "sandbox is not running"));
                }
                assert!(
                    !(b.someones && body.as_object().unwrap().get("denyOut").is_none()),
                    "opened with someone's data in it"
                );
                b.network = body.clone();
                (204, Value::Null, None)
            }
            ("POST", ["sandboxes", sid, "snapshots"]) => {
                self.look(sid);
                let b = &self.sandboxes[*sid];
                if b.state != "running" {
                    return one(error(409, "sandbox is not running"));
                }
                assert_eq!(body["memory"], false);
                assert!(
                    !b.someones && !b.files.contains_key(".recur-identity"),
                    "a snapshot of someone's box"
                );
                self.next += 1;
                let id = format!("snap{}", self.next);
                let t = Template {
                    id: format!("{id}:default"),
                    names: vec![format!("{id}:default")],
                    build: format!("b{}", self.next),
                    builds: 1,
                    status: "ready",
                    cpus: b.cpus,
                    memory_mb: b.memory_mb,
                    files: b.files.clone(),
                    installed: b.installed,
                    ready_once: true,
                    ..Template::default()
                };
                self.templates.insert(t.id.clone(), t);
                (
                    201,
                    json!({ "snapshotID": format!("{id}:default"), "names": [format!("my-team/{id}:default")] }),
                    None,
                )
            }
            ("DELETE", ["templates", id]) => match self.templates.remove(*id) {
                Some(_) => (204, Value::Null, None),
                None => one(error(404, &format!("template '{id}' not found"))),
            },
            ("POST", ["v3", "templates"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                assert!(
                    name.len() <= 128
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                    "{name}"
                );
                self.next += 1;
                let build = format!("build{}", self.next);
                let id = match self.template(&name) {
                    Some(t) => t.id.clone(),
                    None => format!("tpl{}", self.next),
                };
                let t = self
                    .templates
                    .entry(id.clone())
                    .or_insert_with(|| Template {
                        id: id.clone(),
                        names: vec![name.clone()],
                        ..Template::default()
                    });
                (t.build, t.status, t.builds) = (build.clone(), "waiting", t.builds + 1);
                (t.cpus, t.memory_mb) = (
                    body["cpuCount"].as_u64().unwrap() as u32,
                    body["memoryMB"].as_u64().unwrap() as u32,
                );
                (
                    202,
                    json!({ "templateID": id, "buildID": build, "public": false, "names": [name], "tags": ["default"], "aliases": [] }),
                    None,
                )
            }
            ("POST", ["v2", "templates", id, "builds", build]) => {
                let polls = self.build_polls;
                // An older build of it starts too; the template has the latest.
                let known = build.starts_with("build");
                let Some(t) = self.templates.get_mut(*id).filter(|_| known) else {
                    return one(error(404, "build not found"));
                };
                let from = body["fromImage"].as_str().unwrap();
                assert!(
                    from.starts_with("node:") && from.contains("trixie"),
                    "{from}"
                );
                for step in body["steps"].as_array().unwrap() {
                    let kind = step["type"].as_str().unwrap();
                    assert!(["RUN", "ENV", "USER", "WORKDIR"].contains(&kind), "{kind}");
                    assert!(step["args"].as_array().is_some_and(|a| !a.is_empty()));
                }
                (t.from, t.steps, t.status, t.polls) =
                    (from.to_owned(), body["steps"].clone(), "building", polls);
                (202, Value::Null, None)
            }
            ("GET", ["v2", "templates", name]) => {
                let fail = self.fail_build;
                let Some(id) = self.template(name).map(|t| t.id.clone()) else {
                    return one(error(404, &format!("template '{name}' not found")));
                };
                let t = self.templates.get_mut(&id).unwrap();
                if t.status == "building" {
                    match t.polls {
                        0 => {
                            t.status = if fail.is_some() { "error" } else { "ready" };
                            t.ready_once |= fail.is_none();
                        }
                        _ => t.polls -= 1,
                    }
                }
                let mut v = json!({
                    "templateID": t.id, "names": t.names, "public": false,
                    "createdAt": iso(now()), "updatedAt": iso(now()), "createdBy": null,
                    "lastSpawnedAt": null, "spawnCount": 0, "buildCount": t.builds,
                    "isDefault": false, "buildStatus": t.status,
                });
                if t.ready_once {
                    v["defaultBuild"] = json!({ "buildID": t.build, "status": "ready", "createdAt": iso(now()),
                        "updatedAt": iso(now()), "cpuCount": t.cpus, "memoryMB": t.memory_mb });
                }
                (200, v, None)
            }
            ("GET", ["templates", id, "builds", build, "status"]) => {
                let fail = self.fail_build.take();
                let known = build.starts_with("build");
                let Some(t) = self.templates.get(*id).filter(|_| known) else {
                    return one(error(404, "build not found"));
                };
                let mut v = json!({ "templateID": t.id, "buildID": build, "status": t.status, "logs": [], "logEntries": [] });
                if let Some(step) = fail.filter(|_| t.status == "error") {
                    v["reason"] = json!({ "message": "E: Unable to locate package libjavascriptcoregtk-6.0-1", "step": step });
                }
                (200, v, None)
            }
            _ => one(error(404, "no such route")),
        }
    }

    fn create(&mut self, body: &Value) -> Answer {
        let secs = body["timeout"].as_u64().unwrap();
        if secs > self.cap {
            return error(
                400,
                &format!("Timeout cannot be greater than {} hours", self.cap / 3600),
            );
        }
        let name = body["templateID"].as_str().unwrap();
        let Some(t) = self.template(name).filter(|t| t.ready_once) else {
            return error(404, &format!("template '{name}' not found"));
        };
        let (template, cpus, memory_mb) = (t.id.clone(), t.cpus, t.memory_mb);
        let (files, installed) = (t.files.clone(), t.installed);
        let net = &body["network"];
        assert_eq!(net["allowPublicTraffic"], false, "a port of its own");
        let mut network = net.clone();
        network
            .as_object_mut()
            .unwrap()
            .remove("allowPublicTraffic");
        if let Some(bad) = check_network(&network) {
            return bad;
        }
        assert_eq!(body["autoPause"], true);
        let metadata = body["metadata"].clone();
        assert!(metadata.as_object().unwrap().values().all(Value::is_string));
        self.next += 1;
        let sid = format!(
            "i{:04}x{}",
            self.next,
            &recur_base::hex(Sha256::digest(name))[..8]
        );
        let vm = Vm {
            template,
            state: "running",
            metadata,
            env: body["envVars"].clone(),
            network,
            public: false,
            auto_pause: true,
            cpus,
            memory_mb,
            until: now() + secs * 1000,
            files,
            installed,
            envd_token: format!("envd-{}", self.next),
            traffic: format!("traffic-{}", self.next),
            unlisted: self.list_lag,
            ..Vm::default()
        };
        self.sandboxes.insert(sid.clone(), vm);
        (201, self.made(&sid))
    }

    /// The commands the driver and provisioning run, known by what is in them: what it ends with,
    /// and what it says on each stream.
    fn command(&mut self, sid: &str, script: &str, root: bool) -> (i32, String, String) {
        assert!(
            script.starts_with("{\n") && script.ends_with("\n}\n"),
            "not whole"
        );
        let Some(b) = self.sandboxes.get_mut(sid) else {
            return (1, String::new(), "gone".into());
        };
        let open = !b.network["denyOut"]
            .as_array()
            .is_some_and(|d| d.iter().any(|x| x == ALL));
        let (mut code, mut said) = (0, String::new());
        if script.contains("chmod ") && script.contains("|| exit 1") && !root {
            for line in script.lines().filter_map(|l| l.strip_prefix("chmod ")) {
                let (mode, rest) = line.split_once(" -- ").unwrap();
                let path = rest.trim_end_matches(" || exit 1").trim_matches('\'');
                assert!(b.files.contains_key(path), "{path} was not placed");
                b.modes
                    .insert(path.to_owned(), u32::from_str_radix(mode, 8).unwrap());
            }
        } else if script.contains("apt-get install") {
            assert!(root, "packages need root");
        } else if script.contains("tar -xzf .recur-host.tar.gz") {
            assert!(b.files.remove(".recur-host.tar.gz").is_some());
            b.installed = true;
        } else if script.contains("rm -rf \"$data\"") {
            b.files.remove(".recur-identity");
            b.files.remove(".recur-env");
        } else if script.contains("pgrep -f /tmp/ws.js") {
            code = i32::from(b.server.is_empty());
        } else if script.contains("/tmp/ws.js") {
            let addr = script.lines().find(|l| l.starts_with("addr=")).unwrap();
            b.server = addr.trim_start_matches("addr=").to_owned();
        } else if script.contains("sleep 600") {
            b.procs.push("sleep");
        } else if script.contains("pgrep -x sleep") {
            code = i32::from(!b.procs.contains(&"sleep"));
        } else if let Some(rest) = script
            .split("https://")
            .nth(1)
            .filter(|_| script.contains("curl "))
        {
            let host = rest.split(['/', ' ', '\'']).next().unwrap();
            match reaches(&b.network, host) {
                true if rest.starts_with(&format!("{host}/headers")) => {
                    let added = &b.network["rules"][host][0]["transform"]["headers"];
                    said = json!({ "headers": added }).to_string();
                }
                true => {}
                false => {
                    (code, said) = (7, format!("curl: (7) Failed to connect to {host} port 443"))
                }
            }
        } else if script.contains("command -v git") {
            said = "/usr/bin/git\n/usr/lib/x86_64-linux-gnu/libjavascriptcoregtk-6.0.so.1".into();
        } else if script.contains("setsid") {
            assert!(!open, "the host starts behind its rule");
            let identity = b.files.remove(".recur-identity");
            if !b.started {
                let quiet = script.contains("RECUR_SANDBOX_QUIET=1");
                self.todo.push(Todo::Up(sid.to_owned(), identity, quiet));
            }
            (b.started, b.someones) = (true, true);
        } else if script.contains("remote.json") {
            code = i32::from(!b.someones);
        } else if script.contains("--version") {
            code = i32::from(!b.installed);
        } else if script.contains("host stop") {
            if b.started {
                self.todo.push(Todo::Down(sid.to_owned(), false));
            }
            b.started = false;
        } else if script.contains("stat -c '%U %a' recur-live") {
            said = format!("{} {:o}", b.owners["recur-live"], b.modes["recur-live"]);
        } else if script.contains("uname -m") {
            said = "x86_64".into();
        } else if script.contains("id -un") {
            said = match root {
                true => "root\n/root",
                false => "user\n/home/user",
            }
            .into();
        } else if script.contains("cat recur-live") {
            said = String::from_utf8_lossy(&b.files["recur-live"]).into_owned();
        } else if script.contains("two streams") {
            return (3, "out".into(), "err".into());
        } else {
            (code, said) = (1, format!("unexpected: {script}"));
        }
        (code, said, String::new())
    }
}

/// What the API refuses of a network rule: a domain to deny, and a key for a domain it cannot
/// reach (docs: Internet access).
fn check_network(n: &Value) -> Option<Answer> {
    let known = ["allowOut", "denyOut", "rules", "allowPublicTraffic"];
    for k in n.as_object().unwrap().keys() {
        assert!(known.contains(&k.as_str()), "{k}");
    }
    for d in n["denyOut"].as_array().into_iter().flatten() {
        let d = d.as_str().unwrap();
        if !d.contains('/') && d.parse::<std::net::IpAddr>().is_err() {
            return Some(error(400, "domains are not supported in denyOut"));
        }
    }
    let closed = n["denyOut"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|d| d == ALL);
    for (domain, rules) in n["rules"].as_object().into_iter().flatten() {
        assert!(domain != "*" && !domain.is_empty());
        for r in rules.as_array().unwrap() {
            assert_eq!(
                r.as_object().unwrap().keys().collect::<Vec<_>>(),
                ["transform"]
            );
            assert!(
                r["transform"]["headers"]
                    .as_object()
                    .unwrap()
                    .values()
                    .all(Value::is_string)
            );
        }
        if closed && !allows(&n["allowOut"], domain) {
            return Some(error(
                400,
                &format!("rule for {domain} needs a matching allowOut entry"),
            ));
        }
    }
    None
}
