//! A server written from the API's description, which refuses what that does not allow: every
//! request is checked against `openapi.json`, and so is every answer it gives. `Hosts` may put real
//! hosts behind its sprites.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

pub use crate::vercel::fake::Hosts;

use super::*;

pub const TOKEN: &str = "sprites-secret-token";

#[derive(Default)]
pub struct Sprite {
    pub labels: Vec<String>,
    pub status: &'static str,
    pub rules: Value,
    pub memory: Option<u64>,
    pub files: BTreeMap<String, Vec<u8>>,
    pub modes: BTreeMap<String, String>,
    /// The keeper's service: empty while there is none.
    pub keeper: &'static str,
    /// In Unix seconds.
    pub until: u64,
    pub env: String,
    /// Looks without anything holding it.
    pub quiet: u32,
    /// The last command, file or connection: it pauses only some time after.
    pub used: Option<std::time::Instant>,
    /// An exec session that is still at work.
    pub busy: bool,
    pub wakes: u32,
    pub installed: bool,
    pub started: bool,
    /// Its host ran since it last woke.
    pub seen: bool,
    /// Its host took an identity.
    pub someones: bool,
    /// Where its host is, when it is a real one.
    pub url: String,
    /// What a live check has listen in it.
    pub server: String,
}

impl Sprite {
    /// What keeps it from pausing: the keeper's task, or a command at work.
    fn held(&self) -> bool {
        let keeper =
            self.keeper == "running" && self.until > now() && !(self.seen && !self.started);
        keeper || self.busy
    }
}

pub enum Fault {
    /// Answered instead, with a body of JSON.
    Status(u16, &'static str, Option<&'static str>),
    Before,
    After,
    Late(Duration),
}

#[derive(Default)]
pub struct Cloud {
    pub sprites: BTreeMap<String, Sprite>,
    pub(super) faults: VecDeque<(&'static str, Fault)>,
    pub log: Vec<String>,
    pub running_limit: Option<u64>,
    hosts: Option<Arc<dyn Hosts>>,
    todo: Vec<Todo>,
    /// Where this server listens, which a proxy without a real host reaches.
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
    now.unwrap().as_secs()
}

type Answer = (u16, Value);

fn error(code: u16, message: &str) -> Answer {
    (code, json!({ "error": message }))
}

static API: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("openapi.json")).unwrap());

fn resolve(schema: &Value) -> &Value {
    match schema["$ref"].as_str() {
        Some(r) => resolve(&API["components"]["schemas"][r.rsplit('/').next().unwrap()]),
        None => schema,
    }
}

/// The API's operation of a request; there is none for what it does not have.
fn operation(method: &str, path: &str) -> &'static Value {
    let parts: Vec<&str> = path.split('/').collect();
    for (template, ops) in API["paths"].as_object().unwrap() {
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

fn check_request(method: &str, path: &str, query: &[(String, String)], body: &Value) {
    let op = operation(method, path);
    let known: Vec<&str> = op["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["in"] == "query")
        .filter_map(|p| p["name"].as_str())
        .collect();
    for (k, _) in query {
        assert!(known.contains(&k.as_str()), "{method} {path} takes no {k}");
    }
    let schema = resolve(&op["requestBody"]["content"]["application/json"]["schema"]);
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
            assert!(
                given.contains_key(k.as_str().unwrap()),
                "{method} {path} needs {k}"
            );
        }
    }
}

/// That an answer of JSON has what the API says it always has.
fn check_answer(method: &str, path: &str, code: u16, body: &Value) {
    let op = operation(method, path);
    let res = &op["responses"][code.to_string()];
    assert!(res.is_object(), "{method} {path} does not answer {code}");
    let schema = resolve(&res["content"]["application/json"]["schema"]);
    if let (Some(given), Some(required)) = (body.as_object(), schema["required"].as_array()) {
        for k in required {
            let k = k.as_str().unwrap();
            assert!(
                given.contains_key(k),
                "{method} {path} answers {k} ({code})"
            );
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
        let state = Arc::new(Mutex::new(Cloud {
            hosts,
            at: at.clone(),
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

    pub fn driver(&self) -> Sprites {
        self.driver_of(TOKEN, "mgr1")
    }

    pub fn driver_of(&self, token: &str, manager: &str) -> Sprites {
        let mut s = Sprites::new(Secret::new(token), manager).unwrap();
        s.base.clone_from(&self.base);
        s
    }

    pub fn fault(&self, at: &'static str, f: Fault) {
        self.state.lock().faults.push_back((at, f));
    }

    pub fn count(&self, what: &str) -> usize {
        let s = self.state.lock();
        s.log.iter().filter(|l| l.starts_with(what)).count()
    }

    pub fn one(&self, f: impl FnOnce(&mut Sprite)) {
        let mut st = self.state.lock();
        f(st.sprites.values_mut().next().expect("a sprite"));
    }
}

type Reply = std::result::Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>>;

fn answer(code: u16, kind: &str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(code)
        .header("content-type", kind)
        .body(Full::new(body.into()))
        .unwrap()
}

async fn handle(state: Arc<Mutex<Cloud>>, mut req: Request<Incoming>) -> Reply {
    let path = req.uri().path().to_owned();
    let query: Vec<(String, String)> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    // What a sprite's own server answers, through the proxy.
    if path == "/health" {
        let up = state.lock().sprites.values().any(|b| b.started);
        let body = json!({ "product": "recur", "protocol": 1 }).to_string();
        return Ok(answer(if up { 200 } else { 502 }, "application/json", body));
    }
    let socket = req
        .headers()
        .get("upgrade")
        .is_some_and(|v| v == "websocket");
    if path == "/ws" {
        let up = state.lock().sprites.values().any(|b| !b.server.is_empty());
        return Ok(match up {
            true => upgrade(&mut req, |mut ws| async move {
                let _ = ws.send(Message::Binary(b"recur".to_vec().into())).await;
            }),
            false => answer(502, "text/plain", ""),
        });
    }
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
            let kind = match body.contains("\"type\"") {
                true => "application/problem+json",
                false => "application/json",
            };
            let mut res = answer(*code, kind, *body);
            if let Some(r) = retry {
                res.headers_mut().insert("retry-after", r.parse()?);
            }
            return Ok(res);
        }
        Some(Fault::Before) => return Err("cut".into()),
        Some(Fault::Late(d)) => tokio::time::sleep(*d).await,
        _ => {}
    }
    let auth = req.headers().get("authorization").map(|v| v.as_bytes());
    if auth != Some(format!("Bearer {TOKEN}").as_bytes()) {
        let body = json!({ "error": "unauthorized", "message": "Invalid or expired token" });
        return Ok(answer(401, "application/json", body.to_string()));
    }
    let parts: Vec<String> = path.split('/').skip(1).map(str::to_owned).collect();
    let name = parts.get(2).cloned().unwrap_or_default();
    if socket {
        let what = parts.get(3).map(String::as_str);
        if !state.lock().sprites.contains_key(&name) {
            return Ok(answer(404, "application/json", r#"{"error":"not found"}"#));
        }
        state.lock().wake(&name);
        return Ok(match what {
            Some("exec") => {
                let known = [
                    "cmd",
                    "path",
                    "stdin",
                    "env",
                    "dir",
                    "tty",
                    "max_run_after_disconnect",
                ];
                assert!(query.iter().all(|(k, _)| known.contains(&k.as_str())));
                let cmd: Vec<String> = query
                    .iter()
                    .filter(|(k, _)| k == "cmd")
                    .map(|(_, v)| v.clone())
                    .collect();
                assert_eq!(query.iter().find(|(k, _)| k == "path").unwrap().1, cmd[0]);
                let state = Arc::clone(&state);
                upgrade(&mut req, move |ws| exec(state, name, cmd, ws))
            }
            Some("proxy") => {
                let state = Arc::clone(&state);
                upgrade(&mut req, move |ws| proxy(state, name, ws))
            }
            _ => answer(404, "application/json", r#"{"error":"no such socket"}"#),
        });
    }
    let method = req.method().as_str().to_owned();
    let kind = req
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_owned());
    let body = req.into_body().collect().await?.to_bytes();
    let out = {
        let mut s = state.lock();
        if path.ends_with("/fs/write") {
            check_request(&method, &path, &query, &Value::Null);
            assert_eq!(kind.as_deref(), Some("application/octet-stream"));
            let (code, v) = s.write(&name, &query, &body);
            check_answer(&method, &path, code, &v);
            answer(code, "application/json", v.to_string())
        } else {
            let json: Value = match body.is_empty() {
                true => Value::Null,
                false => serde_json::from_slice(&body)?,
            };
            check_request(&method, &path, &query, &json);
            match s.route(&method, &parts, &query, &json) {
                Ok((code, v)) => {
                    check_answer(&method, &path, code, &v);
                    match (code, &v) {
                        (204, _) => answer(204, "application/json", ""),
                        _ => answer(code, "application/json", v.to_string()),
                    }
                }
                Err(events) => answer(200, "application/x-ndjson", events),
            }
        }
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
                Todo::Up(name, identity, quiet) => {
                    let url = hosts.up(&name, identity, quiet);
                    if let Some(b) = state.lock().sprites.get_mut(&name) {
                        b.url = url;
                    }
                }
                Todo::Down(name, deleted) => hosts.down(&name, deleted),
            }
        }
    })
    .await
}

type ServerSocket = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

fn upgrade<F: Future<Output = ()> + Send + 'static>(
    req: &mut Request<Incoming>,
    then: impl FnOnce(ServerSocket) -> F + Send + 'static,
) -> Response<Full<Bytes>> {
    let key = req.headers().get("sec-websocket-key").unwrap().as_bytes();
    let accept = derive_accept_key(key);
    let up = hyper::upgrade::on(req);
    tokio::spawn(async move {
        let io = TokioIo::new(up.await.unwrap());
        then(WebSocketStream::from_raw_socket(io, Role::Server, None).await).await;
    });
    Response::builder()
        .status(101)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(Full::default())
        .unwrap()
}

async fn exec(state: Arc<Mutex<Cloud>>, name: String, cmd: Vec<String>, mut ws: ServerSocket) {
    let info = json!({ "type": "session_info", "session_id": "17", "command": cmd[0],
        "created": now(), "cols": 0, "rows": 0, "is_owner": true, "tty": false });
    let _ = ws.send(Message::Text(info.to_string().into())).await;
    let mut input = Vec::new();
    while let Some(Ok(m)) = ws.next().await {
        let Message::Binary(b) = m else { continue };
        match b.first() {
            Some(0) => input.extend_from_slice(&b[1..]),
            Some(4) => break,
            _ => panic!("not a frame of stdin"),
        }
    }
    let root = cmd[0] == "sudo";
    let shape = match root {
        true => ["sudo", "-n", "/bin/sh", "-c"].as_slice(),
        false => ["/bin/sh", "-c"].as_slice(),
    };
    assert_eq!(&cmd[..shape.len()], shape);
    let script = String::from_utf8(input).unwrap();
    assert_eq!(cmd[shape.len()], shell::run_stdin(script.len()));
    let (code, said) = state.lock().command(&name, &script, root);
    let (hosts, todo) = {
        let mut s = state.lock();
        (s.hosts.clone(), std::mem::take(&mut s.todo))
    };
    run_todo(&state, hosts, todo).await.unwrap();
    for (i, part) in said.as_bytes().chunks(3).enumerate() {
        let mut frame = vec![if i == 0 { 1 } else { 2 }];
        frame.extend_from_slice(part);
        let _ = ws.send(Message::Binary(frame.into())).await;
    }
    let _ = ws.send(Message::Binary(vec![3, code as u8].into())).await;
    let exit = json!({ "type": "exit", "exit_code": code }).to_string();
    let _ = ws.send(Message::Text(exit.into())).await;
    let _ = ws.close(None).await;
}

/// A connection to a port in the sprite: to its real host, or to this server.
async fn proxy(state: Arc<Mutex<Cloud>>, name: String, mut ws: ServerSocket) {
    let Some(Ok(Message::Text(hello))) = ws.next().await else {
        return;
    };
    let hello: Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello, json!({ "host": "localhost", "port": PORT }));
    let to = {
        let s = state.lock();
        let url = s
            .sprites
            .get(&name)
            .map(|b| b.url.clone())
            .unwrap_or_default();
        let url = url.replace("ws://", "").replace("http://", "");
        match url.is_empty() {
            true => s.at.clone(),
            false => url.trim_end_matches('/').to_owned(),
        }
    };
    let Ok(mut tcp) = tokio::net::TcpStream::connect(&to).await else {
        let no = json!({ "status": "error", "message": "connection refused" }).to_string();
        let _ = ws.send(Message::Text(no.into())).await;
        return;
    };
    let yes = json!({ "status": "connected", "target": format!("localhost:{PORT}") });
    if ws
        .send(Message::Text(yes.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    let (mut to, mut from) = ws.split();
    let (mut r, mut w) = tcp.split();
    let up = async {
        while let Some(Ok(m)) = from.next().await {
            match m {
                Message::Binary(b) if w.write_all(&b).await.is_err() => break,
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = w.shutdown().await;
    };
    let down = async {
        let mut buf = vec![0; 32 << 10];
        while let Ok(n) = r.read(&mut buf).await
            && n > 0
        {
            if to
                .send(Message::Binary(buf[..n].to_vec().into()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = to.close().await;
    };
    tokio::select! {
        () = up => {}
        () = down => {}
    }
}

fn view(name: &str, b: &Sprite) -> Value {
    json!({
        "id": format!("sprite-{name}"), "name": name, "organization": "my-org",
        "url": format!("https://{name}-ab12.sprites.app"), "url_settings": { "auth": "sprite" },
        "status": b.status, "labels": b.labels, "created_at": "2026-12-03T10:00:00Z",
        "updated_at": "2026-12-03T10:00:00Z", "version": "v0.0.1", "environment_version": "v0.0.1",
        "last_running_at": null, "last_warming_at": null,
    })
}

fn events(kind: &str) -> String {
    let t = now() * 1000;
    format!(
        "{}\n{}\n",
        json!({ "type": kind, "timestamp": t }),
        json!({ "type": "complete", "timestamp": t })
    )
}

impl Cloud {
    /// Looking at it is when the fake lets time pass: one that nothing holds pauses.
    fn look(&mut self, name: &str) {
        let Some(b) = self.sprites.get_mut(name) else {
            return;
        };
        if b.status != "running" {
            return;
        }
        let idle = b
            .used
            .is_none_or(|u| u.elapsed() > Duration::from_millis(500));
        if b.held() || !idle {
            b.quiet = 0;
            return;
        }
        b.quiet += 1;
        if b.quiet >= 2 {
            (b.status, b.started, b.seen) = ("warm", false, false);
            (b.url, b.server) = (String::new(), String::new());
            self.todo.push(Todo::Down(name.to_owned(), false));
        }
    }

    pub fn wake(&mut self, name: &str) {
        let Some(b) = self.sprites.get_mut(name) else {
            return;
        };
        b.used = Some(std::time::Instant::now());
        if b.status != "running" {
            (b.status, b.quiet) = ("running", 0);
            b.wakes += 1;
        }
    }

    /// `Err` is a stream of events.
    fn route(
        &mut self,
        method: &str,
        parts: &[String],
        query: &[(String, String)],
        body: &Value,
    ) -> std::result::Result<Answer, String> {
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        if let ["v1", "sprites"] = parts[..] {
            return Ok(match method {
                "POST" => {
                    let name = body["name"].as_str().unwrap().to_owned();
                    assert!(name_ok(&name), "{name}");
                    assert_eq!(body["url_settings"], json!({ "auth": "sprite" }));
                    if self.sprites.contains_key(&name) {
                        return Ok(error(409, "a sprite of this name exists"));
                    }
                    let labels: Vec<String> = body["labels"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|l| l.as_str().unwrap().to_owned())
                        .collect();
                    let b = Sprite {
                        labels,
                        status: "running",
                        rules: json!({ "rules": [] }),
                        ..Sprite::default()
                    };
                    let seen = view(&name, &b);
                    self.sprites.insert(name, b);
                    (201, seen)
                }
                _ => {
                    let prefix = q("prefix").unwrap_or_default().to_owned();
                    let names: Vec<String> = self
                        .sprites
                        .keys()
                        .filter(|n| n.starts_with(&prefix))
                        .cloned()
                        .collect();
                    for n in &names {
                        self.look(n);
                    }
                    let from: usize = q("continuation_token").map_or(0, |c| c.parse().unwrap());
                    // Pages of two, and one row twice.
                    let page: Vec<Value> = names
                        .iter()
                        .skip(from)
                        .take(3)
                        .map(|n| view(n, &self.sprites[n]))
                        .collect();
                    let next = (from + 2 < names.len()).then(|| (from + 2).to_string());
                    let running = self.sprites.values().filter(|b| b.status == "running");
                    let org = json!({ "name": "my-org", "running_limit": self.running_limit,
                        "warm_limit": null });
                    (
                        200,
                        json!({
                            "sprites": page, "data": page, "has_more": next.is_some(),
                            "next_continuation_token": next,
                            "pagination": { "next_page_token": next, "page_size": 50 },
                            "running": running.count(), "warm": 0, "suspended": 0, "cold": 0,
                            "org": org, "name": "my-org", "running_limit": self.running_limit,
                            "warm_limit": null,
                        }),
                    )
                }
            });
        }
        let name = parts[2].to_owned();
        if !self.sprites.contains_key(&name) {
            return Ok(error(404, "sprite not found"));
        }
        match (method, &parts[3..]) {
            ("GET", []) => {
                self.look(&name);
                Ok((200, view(&name, &self.sprites[&name])))
            }
            ("DELETE", []) => {
                self.sprites.remove(&name);
                self.todo.push(Todo::Down(name, true));
                Ok((204, Value::Null))
            }
            ("POST", ["policy", "network"]) => {
                for r in body["rules"].as_array().unwrap() {
                    assert!(["allow", "deny"].contains(&r["action"].as_str().unwrap()));
                    assert!(!r["domain"].as_str().unwrap().is_empty());
                }
                let b = self.sprites.get_mut(&name).unwrap();
                let open = body["rules"].as_array().unwrap().is_empty();
                assert!(!(b.someones && open), "opened with someone's data in it");
                b.rules = body.clone();
                Ok((204, Value::Null))
            }
            ("POST", ["policy", "resources"]) => {
                let b = self.sprites.get_mut(&name).unwrap();
                b.memory = body["memory"]["limit_mb"].as_u64();
                Ok((204, Value::Null))
            }
            ("GET", ["exec"]) => {
                let b = &self.sprites[&name];
                let sessions: Vec<Value> = b
                    .busy
                    .then(|| {
                        json!({ "id": "17", "command": "make",
                    "created": "2026-12-03T10:00:00Z", "is_active": true, "tty": false,
                    "workdir": "/home/sprite", "bytes_per_second": 0 })
                    })
                    .into_iter()
                    .collect();
                Ok((
                    200,
                    json!({ "count": sessions.len(), "sessions": sessions }),
                ))
            }
            ("POST", ["exec", id, "kill"]) => {
                let b = self.sprites.get_mut(&name).unwrap();
                if *id != "17" {
                    return Ok(error(404, "no such session"));
                }
                if !b.busy {
                    return Ok((410, Value::Null));
                }
                b.busy = false;
                Err(events("killed"))
            }
            ("GET", ["services", KEEPER]) => {
                let b = &self.sprites[&name];
                if b.keeper.is_empty() {
                    return Ok(error(404, "service not found"));
                }
                let state = json!({ "name": KEEPER, "status": b.keeper,
                    "started_at": "2026-12-03T10:00:00Z", "next_restart_at": "" });
                Ok((
                    200,
                    json!({ "name": KEEPER, "cmd": "/bin/sh", "args": ["x"],
                    "needs": null, "state": state }),
                ))
            }
            ("PUT", ["services", KEEPER]) => {
                assert_eq!(body["cmd"], "/bin/sh");
                let script = body["args"][0].as_str().unwrap();
                assert_eq!(script, "/home/sprite/.recur-box/keeper.sh");
                let b = self.sprites.get_mut(&name).unwrap();
                assert!(b.files.contains_key(".recur-box/keeper.sh"));
                if b.keeper == "running" {
                    return Ok((200, json!({ "message": "already running", "name": KEEPER })));
                }
                b.keeper = "running";
                Err(events("started"))
            }
            ("POST", ["services", KEEPER, what @ ("start" | "stop")]) => {
                let b = self.sprites.get_mut(&name).unwrap();
                if b.keeper.is_empty() {
                    return Ok(error(404, "service not found"));
                }
                b.keeper = if *what == "start" {
                    "running"
                } else {
                    "stopped"
                };
                Err(events(if *what == "start" {
                    "started"
                } else {
                    "stopped"
                }))
            }
            _ => Ok(error(404, "no such route")),
        }
    }

    fn write(&mut self, name: &str, query: &[(String, String)], body: &[u8]) -> Answer {
        let q = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        if !self.sprites.contains_key(name) {
            return error(404, "sprite not found");
        }
        self.wake(name);
        let path = q("path").unwrap();
        let mode = q("mode").unwrap();
        assert!(mode.len() == 4 && mode.starts_with('0'), "{mode}");
        assert_eq!(q("mkdirParents").as_deref(), Some("true"));
        let b = self.sprites.get_mut(name).unwrap();
        b.files.insert(path.clone(), body.to_vec());
        b.modes.insert(path.clone(), mode.clone());
        let full = match path.starts_with('/') {
            true => path,
            false => format!("/home/sprite/{path}"),
        };
        (
            200,
            json!({ "path": full, "size": body.len(), "mode": mode }),
        )
    }

    /// The commands the driver and provisioning run, known by what is in them.
    fn command(&mut self, name: &str, script: &str, root: bool) -> (i32, String) {
        assert!(
            script.starts_with("{\n") && script.ends_with("\n}\n"),
            "not whole"
        );
        assert!(script.contains(ENV));
        let Some(b) = self.sprites.get_mut(name) else {
            return (1, "gone".into());
        };
        b.used = Some(std::time::Instant::now());
        let open = b.rules["rules"].as_array().is_some_and(Vec::is_empty);
        let secs = |s: &str| -> u64 {
            let at = s.rsplit("+ ").next().unwrap();
            at.split(')').next().unwrap().trim().parse().unwrap()
        };
        let (mut code, mut said) = (0, String::new());
        if script.contains("RECUR_KEEPER") {
            assert!(!root);
            let between = |from: &str, to: &str| {
                let rest = script.split(from).nth(1)?;
                rest.split(to).next().map(str::to_owned)
            };
            let keeper = between("<<'RECUR_KEEPER'\n", "\nRECUR_KEEPER\n").unwrap();
            assert_eq!(keeper, KEEP);
            b.files.insert(".recur-box/keeper.sh".into(), keeper.into());
            if let Some(env) = between("<<'RECUR_ENV'\n", "\nRECUR_ENV\n") {
                b.env = env;
            }
            b.until = now() + secs(script);
            said = "/home/sprite".into();
        } else if script.contains("old=$(cat until") {
            b.until = b.until.max(now() + secs(script));
            said = b.until.to_string();
        } else if script.contains("pkill -KILL -x recur-host") {
            if b.started {
                self.todo.push(Todo::Down(name.to_owned(), false));
            }
            (b.started, b.until) = (false, 0);
        } else if script.contains("apt-get install") {
            assert!(
                root && (open || b.someones),
                "packages need root and the network"
            );
        } else if script.contains("tar -xzf .recur-host.tar.gz") {
            assert!(b.files.remove(".recur-host.tar.gz").is_some());
            b.installed = true;
        } else if script.contains("rm -rf \"$data\"") {
            b.files.remove(".recur-identity");
        } else if script.contains("pgrep -f /tmp/ws.js") {
            code = i32::from(b.server.is_empty());
        } else if script.contains("/tmp/ws.js") {
            let addr = script.lines().find(|l| l.starts_with("addr=")).unwrap();
            b.server = addr.trim_start_matches("addr=").to_owned();
        } else if script.contains("command -v git") {
            said = "/usr/bin/git".into();
        } else if script.contains("getent hosts") {
            let rules = b.rules["rules"].as_array().cloned().unwrap_or_default();
            let allowed = |d: &str| {
                rules.is_empty()
                    || rules
                        .iter()
                        .any(|r| r["domain"] == d && r["action"] == "allow")
            };
            let host = script.split("getent hosts ").nth(1).unwrap();
            let host = host.split_whitespace().next().unwrap();
            code = i32::from(!allowed(host));
        } else if script.contains("setsid") {
            assert!(!open, "the host starts behind its rule");
            let identity = b.files.remove(".recur-identity");
            if !b.started {
                let quiet = script.contains("RECUR_SANDBOX_QUIET=1");
                self.todo.push(Todo::Up(name.to_owned(), identity, quiet));
            }
            (b.started, b.seen, b.someones) = (true, true, true);
        } else if script.contains("remote.json") {
            code = i32::from(!b.someones);
        } else if script.contains("--version") {
            code = i32::from(!b.installed);
        } else if script.contains("host stop") {
            b.started = false;
            self.todo.push(Todo::Down(name.to_owned(), false));
        } else if script.contains("stat -c '%U %a' recur-live") {
            said = format!("sprite {}", &b.modes["recur-live"][1..]);
        } else if script.contains("uname -m") {
            said = "x86_64".into();
        } else if script.contains("id -un") {
            said = match root {
                true => "root\n/root",
                false => "sprite\n/home/sprite",
            }
            .into();
        } else if script.contains("apt-cache") {
            said = "2.50".into();
        } else if script.contains("cat recur-live") {
            said = String::from_utf8_lossy(&b.files["recur-live"]).into_owned();
        } else if script.contains("two streams") {
            (code, said) = (3, "outerr".into());
        } else {
            (code, said) = (1, format!("unexpected: {script}"));
        }
        (code, said)
    }
}
