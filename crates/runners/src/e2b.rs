//! Sandboxes at E2B, over its REST API and `envd`, its agent in each sandbox.
//!
//! Paths and bodies are those of the OpenAPI document the `e2b` SDK 2.67.1 pins (runtime commit
//! 75d4fae, read 2026-12-04; `e2b/openapi.json` is that copy, and the fake server checks every
//! request and answer against it). Commands and files go to `envd`: its HTTP API (`e2b/envd.json`)
//! and the Connect RPC of `e2b/process.proto`, in Connect's JSON form. The host of a sandbox's
//! port and the traffic token's header are only in the SDK's source. No account was at hand: what
//! could not be verified is in `docs/places.md`.
//!
//! A sandbox is a VM made from a template; Recur's is built on the account the first time a size
//! is asked for. Pausing keeps memory and disk until the sandbox is deleted, and at its timeout it
//! pauses by itself. E2B names a sandbox, so the box's id is in its metadata and found by it. The
//! host's port refuses whoever lacks the sandbox's traffic token, which a loopback port of this
//! process adds, so nothing outside reaches it and nothing inside sees the token.

#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod live;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::Secret;
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Price, Result,
    Sandbox, Size, Source, Spec, State, name_ok,
};
use crate::provision::PORT;
use crate::shell;

/// E2B's own.
pub const API: &str = "https://api.e2b.app";
const MANAGER: &str = "recur-manager";
const SANDBOX: &str = "recur-sandbox";
const ENVD: u16 = 49983;
/// Of a run on Pro; an hour on Hobby (docs: Sandbox persistence).
const DAY: Duration = Duration::from_secs(24 * 3600);
const MAX_TEXT: usize = 64 << 10;
/// About four seconds a GiB (docs: Sandbox persistence).
const PAUSING: Duration = Duration::from_secs(300);
const BUILDING: Duration = Duration::from_secs(1800);
const ALL: &str = "0.0.0.0/0";
const DOCKERFILE: &str = include_str!("../image/Dockerfile");

/// The usage rates of every plan (e2b.dev/pricing, read 2026-12-04): $0.000014 a vCPU-second and
/// $0.0000045 a GiB-second. The disk is not billed, and neither is a paused sandbox.
const PRICES: &[Price] = &[
    Price {
        what: "vCPU",
        usd: 0.0504,
        per: "vCPU-hour",
    },
    Price {
        what: "Memory",
        usd: 0.0162,
        per: "GiB-hour",
    },
];

#[derive(Clone)]
pub struct E2b {
    base: String,
    /// E2B's own, not a server of the person's.
    own: bool,
    key: Secret,
    manager: String,
    client: reqwest::Client,
    /// For WebSockets, which take HTTP/1.1.
    ws: reqwest::Client,
    /// Between looks at a template that builds or a sandbox that pauses.
    poll: Duration,
}

/// The API of a server as a person gives it: nothing for E2B's own, a domain as the SDK takes one
/// (`E2B_DOMAIN`, whose API is `api.<domain>`), or the API's URL.
pub fn api_of(server: &str) -> Result<String> {
    let s = server.trim().trim_end_matches('/');
    if s.is_empty() {
        return Ok(API.into());
    }
    let url = match s.contains("://") {
        true => s.to_owned(),
        false => format!("https://api.{s}"),
    };
    let bad = || {
        Error::Rejected(format!(
            "{s:?} isn't an https:// E2B server address. The API key must not be sent unencrypted. Leave it empty to use E2B's hosted API."
        ))
    };
    let u = url::Url::parse(&url).map_err(|_| bad())?;
    let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let ok = (u.scheme() == "https" || (u.scheme() == "http" && local))
        && u.host_str().is_some()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none();
    match ok {
        true => Ok(u.as_str().trim_end_matches('/').to_owned()),
        false => Err(bad()),
    }
}

impl E2b {
    /// An API key of the team whose sandboxes these are, and its server (`api_of`). `manager`
    /// tags everything made: its machine id will do.
    pub fn new(key: Secret, server: &str, manager: &str) -> Result<Self> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if !plain(manager) {
            return Err(Error::Rejected("not a valid Manager ID".into()));
        }
        let client = |ws: bool| {
            recur_http::client(|b| {
                let b = b
                    .connect_timeout(Duration::from_secs(30))
                    .redirect(reqwest::redirect::Policy::none());
                match ws {
                    true => b.http1_only(),
                    // A command's stream has a keepalive every 50 seconds.
                    false => b.read_timeout(Duration::from_secs(120)),
                }
            })
        };
        let base = api_of(server)?;
        Ok(Self {
            own: base == API,
            base,
            key,
            manager: manager.to_owned(),
            client: client(false),
            ws: client(true),
            poll: Duration::from_secs(3),
        })
    }

    /// Where a person resolves what E2B refuses.
    fn dashboard(&self) -> String {
        match self.own {
            true => "e2b.dev/dashboard".into(),
            false => format!("the dashboard of {}", self.host()),
        }
    }

    fn host(&self) -> String {
        let u = url::Url::parse(&self.base).expect("a checked URL");
        u[url::Position::BeforeHost..url::Position::AfterPort].to_owned()
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> reqwest::RequestBuilder {
        let mut url = url::Url::parse(&format!("{}{path}", self.base)).expect("a fixed URL");
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        self.client
            .request(method, url)
            .header("x-api-key", self.key.expose())
            .timeout(Duration::from_secs(120))
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let res = req.send().await.map_err(|e| {
            Error::transient(format!(
                "{}\n\nCan't reach the E2B API from this computer. Run `curl -sI {}/health` to test the connection.",
                e.without_url(),
                self.base
            ))
        })?;
        match res.status().is_success() {
            true => Ok(res),
            false => Err(self.refused(res).await),
        }
    }

    /// Its answer, `Null` for none.
    async fn json(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let text = self
            .send(req)
            .await?
            .text()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        match text.trim().is_empty() {
            true => Ok(Value::Null),
            false => serde_json::from_str(&text).map_err(Error::transient),
        }
    }

    /// The key that makes a call made again the same call (docs: Idempotency-Key): kept until
    /// the call is answered, so a retry after a lost answer is not made twice and the next is new.
    async fn once(&self, what: &str, req: reqwest::RequestBuilder) -> Result<Value> {
        let at = format!("{}/{}/{what}", self.base, self.manager);
        let key = ONCE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(at.clone())
            .or_insert_with(|| {
                let mut b = [0u8; 20];
                getrandom::fill(&mut b).expect("the OS random source");
                format!("recur-{}", recur_base::hex(b))
            })
            .clone();
        let answer = self.json(req.header("idempotency-key", key)).await;
        if !matches!(answer, Err(Error::Transient { .. })) {
            ONCE.lock().unwrap_or_else(|p| p.into_inner()).remove(&at);
        }
        answer
    }

    /// Sandboxes with all of `metadata`, running or paused, each once.
    async fn listed(&self, metadata: &[(&str, &str)]) -> Result<Vec<Value>> {
        let filter = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(metadata)
            .finish();
        let (mut out, mut next) = (Vec::<Value>::new(), String::new());
        loop {
            let mut query = vec![
                ("metadata", filter.as_str()),
                ("state", "running,paused"),
                ("limit", "100"),
            ];
            if !next.is_empty() {
                query.push(("nextToken", &next));
            }
            let res = self
                .send(self.request(Method::GET, "/v2/sandboxes", &query))
                .await?;
            let token = res
                .headers()
                .get("x-next-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let page: Value = res
                .json()
                .await
                .map_err(|e| Error::transient(e.without_url()))?;
            for s in page.as_array().into_iter().flatten() {
                let all = metadata.iter().all(|(k, v)| s["metadata"][k] == *v);
                let new = !out.iter().any(|o| o["sandboxID"] == s["sandboxID"]);
                if all && new && s["sandboxID"].is_string() {
                    out.push(s.clone());
                }
            }
            match !token.is_empty() && token != next {
                true => next = token,
                false => return Ok(out),
            }
        }
    }

    /// Every sandbox of the box `id`, the one it is first. More than one were made by calls whose
    /// answers were lost.
    async fn all_of(&self, id: &str) -> Result<Vec<Value>> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        let mut all = self
            .listed(&[(MANAGER, &self.manager), (SANDBOX, id)])
            .await?;
        all.sort_by(|a, b| a["sandboxID"].as_str().cmp(&b["sandboxID"].as_str()));
        Ok(all)
    }

    /// Its sandboxes: the one last made here first, then the list's. E2B's list may still lack a
    /// sandbox just made, or have one just killed.
    async fn sids(&self, id: &str) -> Result<Vec<String>> {
        let mut sids: Vec<String> = made()
            .get(&self.made_key(id))
            .cloned()
            .into_iter()
            .collect();
        for s in self.all_of(id).await? {
            let s = sid(&s)?;
            if !sids.contains(&s) {
                sids.push(s);
            }
        }
        Ok(sids)
    }

    /// The box as the API has it, asked of each sandbox the list may have wrong.
    async fn find(&self, id: &str) -> Result<Value> {
        for sid in self.sids(id).await? {
            let path = format!("/sandboxes/{sid}");
            match self.json(self.request(Method::GET, &path, &[])).await {
                Ok(d) => return Ok(d),
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Err(Error::NotFound(format!("sandbox {id} not found")))
    }

    fn made_key(&self, id: &str) -> String {
        format!("{}/{}/{id}", self.base, self.manager)
    }

    /// Its sandbox's id, and all the API says of it.
    async fn detail(&self, id: &str) -> Result<(String, Value)> {
        let d = self.find(id).await?;
        Ok((sid(&d)?, d))
    }

    async fn running(&self, id: &str) -> Result<(String, Value)> {
        let (sid, d) = self.detail(id).await?;
        match read(id, &d).state {
            State::Running => Ok((sid, d)),
            _ => Err(Error::transient(format!("{id} is not running"))),
        }
    }

    async fn kill(&self, sid: &str) -> Result<()> {
        let path = format!("/sandboxes/{}", plain(sid)?);
        match self.json(self.request(Method::DELETE, &path, &[])).await {
            Ok(_) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        forget(&self.base, sid);
        Ok(())
    }

    /// Recur's template of a size: built the first time, and waited for while it builds.
    async fn template(&self, size: Size) -> Result<String> {
        let (from, steps) = recipe();
        let hash = recur_base::hex(Sha256::digest(format!("{from}{steps}")));
        let name = format!(
            "recur-box-{}-{}c{}m",
            &hash[..12],
            size.cpus,
            size.memory_mb
        );
        let until = Instant::now() + BUILDING;
        let mut ours: Option<(String, String)> = None;
        loop {
            let path = format!("/v2/templates/{name}");
            let found = match self.json(self.request(Method::GET, &path, &[])).await {
                Ok(t) => Some(t),
                Err(Error::NotFound(_)) => None,
                Err(e) => return Err(e),
            };
            let status = found.as_ref().and_then(|t| t["buildStatus"].as_str());
            // One that was built: a rebuild may run, and sandboxes start from the last.
            if status == Some("ready")
                || found
                    .as_ref()
                    .is_some_and(|t| t["defaultBuild"].is_object())
            {
                return Ok(name);
            }
            match (status, &ours) {
                (Some("error"), Some(b)) => return Err(self.failed(b).await),
                (Some("building"), _) | (Some("waiting"), Some(_)) => {}
                // None, one that failed before, or one whose start never came.
                _ => ours = Some(self.build(&name, size, &from, &steps).await?),
            }
            if Instant::now() > until {
                return Err(Error::transient(format!(
                    "Recur's template {name} is still building on E2B after {} minutes",
                    BUILDING.as_secs() / 60
                )));
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    async fn build(
        &self,
        name: &str,
        size: Size,
        from: &str,
        steps: &Value,
    ) -> Result<(String, String)> {
        let body = json!({ "name": name, "cpuCount": size.cpus, "memoryMB": size.memory_mb });
        let req = self.request(Method::POST, "/v3/templates", &[]).json(&body);
        let made = self.json(req).await?;
        let (tid, bid) = (sid_of(&made["templateID"])?, sid_of(&made["buildID"])?);
        let start = json!({ "fromImage": from, "steps": steps });
        let path = format!("/v2/templates/{tid}/builds/{bid}");
        self.json(self.request(Method::POST, &path, &[]).json(&start))
            .await?;
        Ok((tid, bid))
    }

    async fn failed(&self, (tid, bid): &(String, String)) -> Error {
        let path = format!("/templates/{tid}/builds/{bid}/status");
        let why = match self.json(self.request(Method::GET, &path, &[])).await {
            Ok(s) => {
                let at = s["reason"]["step"].as_str().filter(|s| !s.is_empty());
                let m = s["reason"]["message"].as_str().unwrap_or("no reason given");
                at.map_or(m.to_owned(), |at| format!("{m} (step {at})"))
            }
            Err(e) => e.to_string(),
        };
        Error::Rejected(format!(
            "Recur's template failed to build: {why}\n\nTry again. If it fails the same way, check the build log under Templates at {}.",
            self.dashboard()
        ))
    }

    /// A command to its end, through `envd`: the script on its standard input.
    async fn run(&self, sid: &str, d: &Value, exec: &Exec<'_>) -> Result<Output> {
        let envd = self.envd(sid, d);
        let script = shell::whole(exec.script);
        let start = json!({
            "process": { "cmd": "/bin/sh", "args": ["-c", shell::run_stdin(script.len())] },
            "stdin": true,
        });
        let req = envd
            .rpc(&self.client, "Start", exec.root)
            .header("content-type", "application/connect+json")
            .timeout(exec.limit + Duration::from_secs(60))
            .body(envelope(&start));
        let mut res = envd.send(req).await?;
        let (mut buf, mut text, mut code) = (Vec::new(), Vec::new(), None);
        loop {
            let chunk = res
                .chunk()
                .await
                .map_err(|e| Error::transient(e.without_url()))?;
            let Some(chunk) = chunk else { break };
            buf.extend_from_slice(&chunk);
            while let Some((flags, msg)) = unframe(&mut buf) {
                let ev = &msg["event"];
                if flags & 2 != 0 {
                    if let Some(m) = msg["error"]["message"].as_str() {
                        return Err(Error::transient(format!("the sandbox's agent: {m}")));
                    }
                } else if let Some(pid) = ev["start"]["pid"].as_u64() {
                    let selector = json!({ "process": { "pid": pid } });
                    let mut input = selector.clone();
                    input["input"] = json!({ "stdin": B64.encode(&script) });
                    envd.unary(&self.client, "SendInput", exec.root, &input)
                        .await?;
                    // A short script has run and ended once all of it arrived.
                    match envd
                        .unary(&self.client, "CloseStdin", exec.root, &selector)
                        .await
                    {
                        Ok(()) | Err(Error::NotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                } else if let Some(data) = ev["data"].as_object() {
                    for b in data.values().filter_map(Value::as_str) {
                        text.extend(B64.decode(b).map_err(Error::transient)?);
                    }
                    if text.len() > 2 * MAX_TEXT {
                        text.drain(..text.len() - MAX_TEXT);
                    }
                } else if ev["end"].is_object() {
                    let end = &ev["end"];
                    // Proto3's JSON leaves out what is zero or false.
                    code = Some(match end["exited"] == true {
                        true => end["exitCode"].as_i64().unwrap_or(0) as i32,
                        false => -1,
                    });
                }
            }
        }
        let code = code.ok_or_else(|| {
            Error::transient("the command's output stream ended before it exited")
        })?;
        let from = text.len().saturating_sub(MAX_TEXT);
        Ok(Output {
            code,
            text: String::from_utf8_lossy(&text[from..]).into_owned(),
        })
    }

    fn envd(&self, sid: &str, d: &Value) -> Envd {
        Envd {
            url: self.port_url(sid, d, ENVD),
            sid: sid.to_owned(),
            token: d["envdAccessToken"].as_str().map(Secret::new),
        }
    }

    /// Where a port of a sandbox is (`ConnectionConfig.getHost` of the SDK).
    fn port_url(&self, sid: &str, d: &Value, port: u16) -> String {
        let domain = match d["domain"].as_str().filter(|d| !d.is_empty()) {
            Some(d) => d.to_owned(),
            None => {
                let host = self.host();
                host.strip_prefix("api.").unwrap_or(&host).to_owned()
            }
        };
        #[cfg(any(test, feature = "testing"))]
        if domain.starts_with("127.0.0.1:") {
            return format!("http://{domain}");
        }
        format!("https://{port}-{sid}.{domain}")
    }

    /// Writes files as the sandbox's user, then gives them their modes.
    async fn place(&self, id: &str, files: &[(&str, u32, Vec<u8>)]) -> Result<()> {
        let (sid, d) = self.running(id).await?;
        let envd = self.envd(&sid, &d);
        let mut modes = "cd \"$HOME\" || exit 1\n".to_owned();
        for (path, mode, body) in files {
            let mut url = url::Url::parse(&format!("{}/files", envd.url)).expect("a URL");
            url.query_pairs_mut()
                .append_pair("path", path)
                .append_pair("username", "user");
            let req = envd
                .headers(self.client.post(url), false)
                .header("content-type", "application/octet-stream")
                .timeout(Duration::from_secs(1800))
                .body(body.clone());
            envd.send(req).await?;
            modes += &format!("chmod {mode:o} -- {} || exit 1\n", shell::quote(path));
        }
        let exec = Exec {
            script: &modes,
            root: false,
            limit: Duration::from_secs(60),
        };
        done(self.run(&sid, &d, &exec).await?)
    }

    /// The loopback port that reaches the host in `sid`, made the first time; `token` is its
    /// traffic token as last given.
    fn tunnel(&self, sid: &str, url: String, token: Option<String>) -> Result<u16> {
        let key = format!("{}/{sid}", self.base);
        let mut all = TUNNELS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = all.get(&key)
            && !t.task.is_finished()
        {
            *t.token.lock().unwrap_or_else(|p| p.into_inner()) = token;
            return Ok(t.port);
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(Error::transient)?;
        listener.set_nonblocking(true).map_err(Error::transient)?;
        let port = listener.local_addr().map_err(Error::transient)?.port();
        let listener = tokio::net::TcpListener::from_std(listener).map_err(Error::transient)?;
        let shared = Arc::new(Mutex::new(token));
        let (client, sid, held) = (self.ws.clone(), sid.to_owned(), Arc::clone(&shared));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let token = held.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let (client, url, sid) = (client.clone(), url.clone(), sid.clone());
                tokio::spawn(async move {
                    if let Err(e) = forward(&client, tcp, &url, &sid, token).await {
                        tracing::debug!("e2b: port: {e}");
                    }
                });
            }
        });
        all.insert(
            key,
            Tunnel {
                port,
                task: task.abort_handle(),
                token: shared,
            },
        );
        Ok(port)
    }

    async fn paused(&self, id: &str) -> Result<()> {
        let until = Instant::now() + PAUSING;
        loop {
            match read(id, &self.find(id).await?).state {
                State::Asleep => return Ok(()),
                _ if Instant::now() > until => {
                    return Err(Error::transient(format!("{id} is still pausing")));
                }
                _ => tokio::time::sleep(self.poll).await,
            }
        }
    }

    /// An answer that is no success, in words that say what it means.
    async fn refused(&self, res: reqwest::Response) -> Error {
        let status = res.status().as_u16();
        let header = |k: &str| {
            res.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let retry_after = header("retry-after")
            .and_then(|v| v.trim().parse().ok())
            .map(Duration::from_secs);
        let again = header("should-retry").map(|v| v == "true");
        let text = res.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or_default();
        let said = body["message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| text.trim().chars().take(200).collect());
        let code = body["error_code"].as_str().unwrap_or_default();
        let message = match said.trim().is_empty() {
            true => format!("E2B returned HTTP {status}"),
            false => format!("{} ({status})", said.trim().trim_end_matches('.')),
        };
        let at = self.dashboard();
        let transient = |message| Error::Transient {
            message,
            retry_after,
        };
        match status {
            401 => Error::Auth(format!(
                "{message}\n\nThe API key is wrong, revoked, or belongs to another team. Create a new one at {at} (API Keys) and save it here."
            )),
            403 => Error::quota(format!(
                "{message}\n\nE2B refused this for the team because of its plan, billing or a block. Check {at}, then try again."
            )),
            404 => Error::NotFound(message),
            410 => Error::Gone(message),
            429 if said.to_ascii_lowercase().contains("concurrent") => Error::quota(format!(
                "{message}\n\nThe team is at its plan's limit of running sandboxes, including ones Recur didn't start. Pause or delete some, or raise the limit at {at}."
            )),
            429 => Error::Quota {
                message,
                retry_after,
            },
            _ if again == Some(true) => transient(message),
            _ if again == Some(false) || code == "sandbox_create_refused" => {
                Error::Rejected(message)
            }
            408 | 409 | 500.. => transient(message),
            _ => Error::Rejected(message),
        }
    }
}

/// A run longer than the plan allows: an hour on Hobby, a day on Pro.
fn too_long(e: Error) -> Error {
    match e {
        Error::Rejected(m) if m.to_ascii_lowercase().contains("timeout") => Error::quota(format!(
            "{m}\n\nThe team's plan allows shorter runs: an hour on Hobby, a day on Pro. Lower the profile's Max run time, or upgrade at e2b.dev/dashboard."
        )),
        e => e,
    }
}

/// `envd` of one sandbox.
struct Envd {
    url: String,
    sid: String,
    token: Option<Secret>,
}

impl Envd {
    /// `root`: as root, else as the sandbox's user (`Authorization: Basic <user>:`).
    fn headers(&self, req: reqwest::RequestBuilder, root: bool) -> reqwest::RequestBuilder {
        let user = if root { "root" } else { "user" };
        let mut req = req
            .basic_auth(user, None::<&str>)
            .header("e2b-sandbox-id", &self.sid)
            .header("e2b-sandbox-port", ENVD.to_string());
        if let Some(t) = &self.token {
            req = req.header("x-access-token", t.expose());
        }
        req
    }

    fn rpc(&self, client: &reqwest::Client, method: &str, root: bool) -> reqwest::RequestBuilder {
        let url = format!("{}/process.Process/{method}", self.url);
        self.headers(client.post(url), root)
            .header("connect-protocol-version", "1")
            .header("keepalive-ping-interval", "50")
    }

    async fn unary(
        &self,
        client: &reqwest::Client,
        method: &str,
        root: bool,
        body: &Value,
    ) -> Result<()> {
        let req = self.rpc(client, method, root).json(body);
        self.send(req.timeout(Duration::from_secs(60)))
            .await
            .map(drop)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let res = req.send().await.map_err(|e| {
            Error::transient(format!("the sandbox didn't respond: {}", e.without_url()))
        })?;
        let status = res.status().as_u16();
        if res.status().is_success() {
            return Ok(res);
        }
        let body: Value = res.json().await.unwrap_or_default();
        let said = body["message"].as_str().unwrap_or_default();
        let message = format!("the sandbox's agent: {said} ({status})");
        Err(match status {
            404 => Error::NotFound(message),
            507 => Error::quota(format!("{message}\n\nThe sandbox's disk is full.")),
            400 | 401 | 403 | 405 | 415 => Error::Rejected(message),
            _ => Error::transient(message),
        })
    }
}

/// A message of a Connect stream: a flag byte, its length, and JSON.
fn envelope(v: &Value) -> Vec<u8> {
    let json = v.to_string().into_bytes();
    let mut out = vec![0];
    out.extend((json.len() as u32).to_be_bytes());
    out.extend(json);
    out
}

/// The first whole message of a stream, taken out of it.
fn unframe(buf: &mut Vec<u8>) -> Option<(u8, Value)> {
    let len = u32::from_be_bytes(buf.get(1..5)?.try_into().ok()?) as usize;
    let msg = buf.get(5..5 + len)?;
    let out = (buf[0], serde_json::from_slice(msg).unwrap_or_default());
    buf.drain(..5 + len);
    Some(out)
}

struct Tunnel {
    port: u16,
    task: tokio::task::AbortHandle,
    token: Arc<Mutex<Option<String>>>,
}

/// Idempotency keys of calls not answered yet.
static ONCE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

/// The sandbox each box was last made as by this process.
static MADE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn made() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    MADE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Loopback ports to sandboxes' hosts, for as long as this process runs.
static TUNNELS: LazyLock<Mutex<HashMap<String, Tunnel>>> = LazyLock::new(Mutex::default);

fn forget(base: &str, sid: &str) {
    let mut all = TUNNELS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(t) = all.remove(&format!("{base}/{sid}")) {
        t.task.abort();
    }
}

/// One request on a loopback connection, sent on with the traffic token; a WebSocket's is then
/// piped both ways. A client sends one request a connection: the answer closes it.
async fn forward(
    client: &reqwest::Client,
    mut tcp: tokio::net::TcpStream,
    url: &str,
    sid: &str,
    token: Option<String>,
) -> Result<()> {
    let mut head = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        let n = tcp.read(&mut chunk).await.map_err(Error::transient)?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&chunk[..n]);
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if head.len() > 64 << 10 {
            return Err(Error::Rejected("request headers are too long".into()));
        }
    };
    let mut rest = head.split_off(end);
    let head = String::from_utf8(head).map_err(Error::transient)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (
        first.next().unwrap_or_default(),
        first.next().unwrap_or("/"),
    );
    let method = Method::from_bytes(method.as_bytes()).map_err(Error::transient)?;
    if !path.starts_with('/') {
        return Err(Error::Rejected("not a path".into()));
    }
    let mut req = client.request(method, format!("{url}{path}"));
    let (mut upgrade, mut length) = (false, 0usize);
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        let (k, v) = (k.trim(), v.trim());
        match k.to_ascii_lowercase().as_str() {
            "host" | "connection" | "keep-alive" | "transfer-encoding" | "te" | "trailer" => {}
            "content-length" => length = v.parse().unwrap_or(0),
            "upgrade" => {
                upgrade = true;
                req = req.header(k, v);
            }
            _ => req = req.header(k, v),
        }
    }
    req = req
        .header("e2b-sandbox-id", sid)
        .header("e2b-sandbox-port", PORT.to_string());
    if let Some(t) = token {
        req = req.header("e2b-traffic-access-token", t);
    }
    if upgrade {
        req = req.header("connection", "Upgrade");
    } else {
        while rest.len() < length {
            let n = tcp.read(&mut chunk).await.map_err(Error::transient)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&chunk[..n]);
        }
        rest.truncate(length);
        req = req.body(std::mem::take(&mut rest));
    }
    let res = req
        .send()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    let status = res.status();
    let mut out = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );
    let switching = upgrade && status.as_u16() == 101;
    for (k, v) in res.headers() {
        let hop = [
            "connection",
            "keep-alive",
            "transfer-encoding",
            "content-length",
        ];
        if switching || !hop.contains(&k.as_str()) {
            out += &format!("{k}: {}\r\n", v.to_str().unwrap_or_default());
        }
    }
    if switching {
        tcp.write_all(format!("{out}\r\n").as_bytes())
            .await
            .map_err(Error::transient)?;
        let mut up = res
            .upgrade()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        if !rest.is_empty() {
            up.write_all(&rest).await.map_err(Error::transient)?;
        }
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut up).await;
        return Ok(());
    }
    let body = res
        .bytes()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    out += &format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    tcp.write_all(out.as_bytes())
        .await
        .map_err(Error::transient)?;
    tcp.write_all(&body).await.map_err(Error::transient)?;
    tcp.shutdown().await.map_err(Error::transient)
}

/// The Dockerfile's step that installs Antigravity.
const AGY_INSTALL: &str = r#"case "$(uname -m)" in x86_64|amd64) a=linux-x64/cli_linux_x64 s=$AGY_X64_SHA512;; *) a=linux-arm/cli_linux_arm64 s=$AGY_ARM64_SHA512;; esac && curl -fsSL -o /tmp/agy.tgz "https://storage.googleapis.com/antigravity-public/antigravity-cli/$AGY/$a.tar.gz" && echo "$s  /tmp/agy.tgz" | sha512sum -c - >/dev/null && tar -xzf /tmp/agy.tgz -C /tmp && install -m 755 /tmp/antigravity /usr/local/bin/agy && rm -f /tmp/agy.tgz /tmp/antigravity"#;

/// The Dockerfile's step that installs mise.
const MISE_INSTALL: &str = r#"case "$(uname -m)" in x86_64|amd64) a=x64 s=$MISE_X64_SHA256;; *) a=arm64 s=$MISE_ARM64_SHA256;; esac && curl -fsSL -o /tmp/mise "https://github.com/jdx/mise/releases/download/v$MISE/mise-v$MISE-linux-$a" && echo "$s  /tmp/mise" | sha256sum -c - >/dev/null && install -m 755 /tmp/mise /usr/local/bin/mise && rm -f /tmp/mise"#;

/// What Recur's template is made of: the image of its Docker boxes without their gate, as E2B
/// keeps the network outside the box, and with the same agent CLIs.
fn recipe() -> (String, Value) {
    let from = DOCKERFILE
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("FROM "))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or("debian:trixie-slim")
        .to_owned();
    let arg = |k: &str| {
        let found = DOCKERFILE
            .lines()
            .find_map(|l| l.strip_prefix("ARG ")?.strip_prefix(k)?.strip_prefix('='));
        found.unwrap_or("latest").trim().to_owned()
    };
    let root = |cmd: String| json!({ "type": "RUN", "args": [cmd, "root"] });
    let steps = json!([
        root("apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
              ca-certificates curl gh git openssh-client procps python3 ripgrep sudo tzdata libjavascriptcoregtk-6.0-1 \
              build-essential pkg-config libssl-dev \
              && rm -rf /var/lib/apt/lists/*".into()),
        root(format!(
            "npm install -g --no-fund --no-audit @anthropic-ai/claude-code@{} @openai/codex@{} opencode-ai@{} \
             && npm cache clean --force",
            arg("CLAUDE_CODE"),
            arg("CODEX"),
            arg("OPENCODE")
        )),
        root(format!(
            "AGY={} AGY_ARM64_SHA512={} AGY_X64_SHA512={}; {}",
            arg("AGY"),
            arg("AGY_ARM64_SHA512"),
            arg("AGY_X64_SHA512"),
            AGY_INSTALL
        )),
        root(format!(
            "MISE={} MISE_ARM64_SHA256={} MISE_X64_SHA256={}; {}",
            arg("MISE"),
            arg("MISE_ARM64_SHA256"),
            arg("MISE_X64_SHA256"),
            MISE_INSTALL
        )),
        { "type": "ENV", "args": ["DISABLE_AUTOUPDATER", "1"] },
        { "type": "USER", "args": ["user"] },
        { "type": "WORKDIR", "args": ["/home/user"] },
    ]);
    (from, steps)
}

fn done(out: Output) -> Result<()> {
    match out.code {
        0 => Ok(()),
        _ if out.text.contains("No space left") => Err(Error::quota(out.text.trim())),
        _ => Err(Error::Rejected(out.text.trim().to_owned())),
    }
}

/// An id of E2B's, as part of a path.
fn plain(id: &str) -> Result<&str> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b));
    match ok {
        true => Ok(id),
        false => Err(Error::transient("a response had no ID")),
    }
}

fn sid_of(v: &Value) -> Result<String> {
    plain(v.as_str().unwrap_or_default()).map(str::to_owned)
}

fn sid(sandbox: &Value) -> Result<String> {
    sid_of(&sandbox["sandboxID"])
}

/// A sandbox as the trait has it; a list's rows have the same fields.
fn read(id: &str, s: &Value) -> Sandbox {
    let state = match s["state"].as_str() {
        Some("running") => State::Running,
        Some("paused") => State::Asleep,
        _ => State::Starting,
    };
    let end = s["endAt"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .and_then(|t| u64::try_from(t.timestamp_millis()).ok())
        .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
    let labels = s["metadata"].as_object().into_iter().flatten();
    Sandbox {
        id: id.to_owned(),
        state,
        expires: end.filter(|_| state == State::Running),
        labels: labels
            .filter(|(k, _)| *k != MANAGER && *k != SANDBOX)
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
            .collect(),
    }
}

/// The API's network rule: allowed domains and every other address denied (allowed entries win).
fn network(n: &Network) -> Value {
    match &n.access {
        Access::Open => json!({}),
        Access::Only(d) if !d.is_empty() => json!({ "allowOut": d, "denyOut": [ALL] }),
        _ => json!({ "denyOut": [ALL] }),
    }
}

#[async_trait]
impl Driver for E2b {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: true,
            keeps_disk: true,
            max_run: Some(DAY),
            can_extend: true,
            // It pauses at its timeout.
            stops_itself: true,
            limits_network: true,
            wakes_on_dial: false,
            snapshots: true,
            // Only the API's key pauses a sandbox before its timeout, and it stays out.
            stops_when_done: false,
        }
    }

    async fn check(&self) -> Result<Account> {
        let ours = self.list().await?;
        Ok(Account {
            name: match self.own {
                true => "E2B team for this API key".into(),
                false => format!("E2B at {}", self.host()),
            },
            arch: "amd64",
            running: ours.iter().filter(|s| s.state == State::Running).count(),
            max_running: None,
            // What a server of one's own costs is its machines'.
            prices: if self.own {
                PRICES.to_vec()
            } else {
                Vec::new()
            },
            no_vms: false,
            prices_url: if self.own {
                "https://e2b.dev/pricing"
            } else {
                ""
            },
        })
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        let mut net = network(&spec.network);
        match self.find(&spec.name).await {
            Ok(s) if read(&spec.name, &s).state == State::Asleep => {
                return self.wake(&spec.name, spec.max_run).await;
            }
            Ok(s) => return Ok(read(&spec.name, &s)),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let template = match &spec.source {
            Source::Default => self.template(spec.size).await?,
            Source::Image(t) | Source::Snapshot(t) => plain(t)
                .map_err(|_| Error::Rejected(format!("{t:?} isn't an E2B template")))?
                .to_owned(),
        };
        let mut metadata: serde_json::Map<String, Value> = spec
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        metadata.insert(MANAGER.into(), self.manager.clone().into());
        metadata.insert(SANDBOX.into(), spec.name.clone().into());
        let env: serde_json::Map<String, Value> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        net["allowPublicTraffic"] = false.into();
        let body = json!({
            "templateID": template,
            "timeout": spec.max_run.as_secs(),
            "autoPause": true,
            "metadata": metadata,
            "envVars": env,
            "network": net,
        });
        let req = self.request(Method::POST, "/v2/sandboxes", &[]).json(&body);
        let kept = match self.once(&spec.name, req).await {
            Ok(answer) => {
                let kept = sid(&answer)?;
                made().insert(self.made_key(&spec.name), kept.clone());
                kept
            }
            // A call like this one whose answer was lost made it.
            Err(e @ (Error::Transient { .. } | Error::Rejected(_))) => {
                match self.detail(&spec.name).await {
                    Ok((kept, _)) => kept,
                    Err(_) => return Err(too_long(e)),
                }
            }
            Err(e) => return Err(e),
        };
        for s in self.sids(&spec.name).await? {
            if s != kept {
                self.kill(&s).await?;
            }
        }
        self.describe(&spec.name).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        Ok(read(id, &self.find(id).await?))
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let all = self.listed(&[(MANAGER, &self.manager)]).await?;
        let mut out: Vec<Sandbox> = Vec::new();
        for s in &all {
            if let Some(id) = s["metadata"][SANDBOX].as_str().filter(|i| name_ok(i))
                && !out.iter().any(|o| o.id == id)
            {
                out.push(read(id, s));
            }
        }
        Ok(out)
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        let found = self.find(id).await?;
        let Some(end) = read(id, &found).expires else {
            return Err(Error::transient(format!("{id} is not running")));
        };
        let want = SystemTime::now() + by;
        if want <= end {
            return Ok(end);
        }
        // From now, also when that is sooner: so only a later end is asked for.
        let body = json!({ "timeout": by.as_secs().max(1) });
        let path = format!("/sandboxes/{}/timeout", sid(&found)?);
        let req = self.request(Method::POST, &path, &[]).json(&body);
        self.json(req).await.map_err(too_long)?;
        // Past what the plan allows it may end sooner.
        Ok(read(id, &self.find(id).await?).expires.unwrap_or(want))
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let s = self.find(id).await?;
        if read(id, &s).state == State::Asleep {
            return Ok(());
        }
        let path = format!("/sandboxes/{}/pause", sid(&s)?);
        let req = self.request(Method::POST, &path, &[]).timeout(PAUSING);
        match self.json(req).await {
            Ok(_) => {}
            // It paused meanwhile, at its timeout.
            Err(e) if read(id, &self.find(id).await?).state == State::Asleep => drop(e),
            Err(e) => return Err(e),
        }
        self.paused(id).await
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let s = self.find(id).await?;
        let mut body = json!({ "timeout": run.as_secs().max(1) });
        // Its memory would bring back an agent that did not answer: it starts from its disk.
        if s["envdUnresponsiveAtPause"] == true {
            body["memory"] = false.into();
        }
        let path = format!("/v2/sandboxes/{}/connect", sid(&s)?);
        let req = self.request(Method::POST, &path, &[]).json(&body);
        self.json(req).await.map_err(too_long)?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        for s in self.sids(id).await? {
            self.kill(&s).await?;
        }
        made().remove(&self.made_key(id));
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let (sid, d) = self.running(id).await?;
        // Of a running one, its end only moves later; the answer has its traffic token.
        let path = format!("/v2/sandboxes/{sid}/connect");
        let req = self
            .request(Method::POST, &path, &[])
            .json(&json!({ "timeout": 1 }));
        let got = self.json(req).await?;
        let token = got["trafficAccessToken"].as_str().map(str::to_owned);
        let url = self.port_url(&sid, &d, PORT);
        Ok(Dial {
            address: format!("ws://127.0.0.1:{}", self.tunnel(&sid, url, token)?),
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        let body = self::network(network);
        let sid = sid(&self.find(id).await?)?;
        let path = format!("/sandboxes/{sid}/network");
        let req = self.request(Method::PUT, &path, &[]).json(&body);
        self.json(req).await.map(drop)
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        let (sid, _) = self.running(id).await?;
        // Of its disk: a box of it starts as from cold, with nothing of this one running.
        let path = format!("/sandboxes/{sid}/snapshots");
        let req = self
            .request(Method::POST, &path, &[])
            .timeout(PAUSING)
            .json(&json!({ "memory": false }));
        let got = self.once(&format!("{id}/snapshot"), req).await?;
        sid_of(&got["snapshotID"])
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        let path = format!("/templates/{}", plain(snapshot)?);
        match self.json(self.request(Method::DELETE, &path, &[])).await {
            Ok(_) | Err(Error::NotFound(_) | Error::Gone(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let (sid, d) = self.running(id).await?;
        self.run(&sid, &d, &exec).await
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let files: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.mode, f.content.clone()))
            .collect();
        self.place(id, &files).await
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let bytes = tokio::fs::read(from).await.map_err(Error::transient)?;
        self.place(id, &[(path, 0o600, bytes)]).await
    }
}

#[cfg(test)]
mod tests;
