//! Machines at InstaBox, over its REST API.
//!
//! Paths and bodies are those of <https://api.instabox.sh/v1/openapi.json> and
//! <https://instabox.sh/docs> (read 2026-12-18). No account was at hand: what could not be
//! verified is in `docs/places.md`.
//!
//! A machine is a Firecracker VM that is paused with its memory and disk. It pauses by itself at
//! its maximum run time, and once nothing has used it for 30 minutes, so a host that is done ends
//! the run. The box's id is in its metadata and found by it. The host's port is published as a
//! private one, whose token a loopback port of this process adds.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

use crate::Secret;
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Price, Result,
    Sandbox, Size, Source, Spec, State, name_ok,
};
use crate::provision::PORT;
use crate::{relay, shell};

const API: &str = "https://api.instabox.sh";
const DASHBOARD: &str = "dashboard.instabox.sh";
const MANAGER: &str = "recur-manager";
const SANDBOX: &str = "recur-sandbox";
/// Of the machine's user, on the disk that is kept.
const HOME: &str = "/data/home";
/// The API's longest command.
const MAX_EXEC: u64 = 600;
const CHANGING: Duration = Duration::from_secs(600);
const SAVING: Duration = Duration::from_secs(1800);

/// The unit prices of the paid plans (instabox.sh/docs/pricing, read 2026-12-18).
const PRICES: &[Price] = &[
    Price {
        what: "vCPU",
        usd: 0.004,
        per: "vCPU-hour",
    },
    Price {
        what: "Memory",
        usd: 0.00225,
        per: "GiB-hour",
    },
    Price {
        what: "Storage beyond the plan's",
        usd: 0.00011,
        per: "GiB-hour",
    },
];

/// The sizes of the largest plan; the others have the first of them.
const SIZES: [(u32, u32); 5] = [(2, 4), (4, 8), (8, 16), (16, 32), (32, 64)];

/// The smallest of `sizes` that has what is asked for, or the largest.
fn fit(size: Size, sizes: &[Size]) -> Option<Size> {
    let by = |s: &&Size| (s.cpus, s.memory_mb);
    let enough = |s: &&Size| s.cpus >= size.cpus && s.memory_mb >= size.memory_mb;
    let found = sizes.iter().filter(enough).min_by_key(by);
    found.or_else(|| sizes.iter().max_by_key(by)).copied()
}

/// What a machine of a size is given, and is paid for, where the plan has it.
pub fn given(size: Size) -> Size {
    let sizes = SIZES.map(|(cpus, gb)| Size {
        cpus,
        memory_mb: gb << 10,
    });
    fit(size, &sizes).unwrap_or(size)
}

/// The publication of each machine's port that this process made, and its token, which the API
/// says once.
static TOKENS: LazyLock<Mutex<HashMap<String, (String, String)>>> = LazyLock::new(Mutex::default);

fn tokens() -> std::sync::MutexGuard<'static, HashMap<String, (String, String)>> {
    TOKENS.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Clone)]
pub struct Instabox {
    base: String,
    key: Secret,
    manager: String,
    client: reqwest::Client,
    /// For WebSockets, which take HTTP/1.1, and for files: a read timeout counts the time a body
    /// takes to send.
    ws: reqwest::Client,
    /// Between looks at a snapshot that is saved.
    poll: Duration,
}

impl Instabox {
    /// An API key of the workspace whose machines these are. `manager` tags everything made: its
    /// machine id will do.
    pub fn new(key: Secret, manager: &str) -> Result<Self> {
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
                    // A command that is quiet has a newline every 15 seconds.
                    false => b.read_timeout(Duration::from_secs(120)),
                }
            })
        };
        Ok(Self {
            base: API.into(),
            key,
            manager: manager.to_owned(),
            client: client(false),
            ws: client(true),
            poll: Duration::from_secs(3),
        })
    }

    fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> RequestBuilder {
        self.request_by(&self.client, method, path, query)
    }

    fn request_by(
        &self,
        client: &reqwest::Client,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> RequestBuilder {
        let mut url = url::Url::parse(&format!("{}{path}", self.base)).expect("a fixed URL");
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        client
            .request(method, url)
            .header("x-api-key", self.key.expose())
            .timeout(Duration::from_secs(120))
    }

    /// A request that the API takes once for its key.
    fn change(&self, method: Method, path: &str) -> RequestBuilder {
        self.request(method, path, &[])
            .header("idempotency-key", random())
    }

    /// Its answer, `Null` for none.
    async fn json(&self, req: RequestBuilder) -> Result<Value> {
        let res = req.send().await.map_err(|e| {
            Error::transient(format!(
                "{}\n\nCan't reach the InstaBox API from this computer. Run `curl -sI {API}` to test the connection.",
                e.without_url()
            ))
        })?;
        let status = res.status();
        let after = res.headers().get("retry-after");
        let after = after.and_then(|v| v.to_str().ok()?.trim().parse().ok());
        let text = res
            .text()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        if !status.is_success() {
            let body: Value = serde_json::from_str(&text).unwrap_or_default();
            return Err(refused(status.as_u16(), &body["error"], after));
        }
        match text.trim().is_empty() {
            true => Ok(Value::Null),
            false => serde_json::from_str(&text).map_err(Error::transient),
        }
    }

    /// The workspace of the key.
    async fn workspace(&self) -> Result<Value> {
        let got = self
            .json(self.request(Method::GET, "/v1/orgs", &[]))
            .await?;
        Ok(got["orgs"][0].clone())
    }

    /// Machines with all of `metadata`, in any state.
    async fn listed(&self, metadata: &[(&str, &str)]) -> Result<Vec<Value>> {
        let terms: Vec<String> = metadata.iter().map(|(k, v)| format!("{k}:{v}")).collect();
        let (mut out, mut next) = (Vec::new(), String::new());
        loop {
            let mut query: Vec<_> = terms.iter().map(|t| ("metadata", t.as_str())).collect();
            if !next.is_empty() {
                query.push(("cursor", &next));
            }
            let page = self
                .json(self.request(Method::GET, "/v1/machines", &query))
                .await?;
            let all = page["machines"].as_array().into_iter().flatten();
            out.extend(
                all.filter(|m| metadata.iter().all(|(k, v)| m["metadata"][k] == *v))
                    .filter(|m| m["state"] != "deleted")
                    .cloned(),
            );
            match page["nextCursor"].as_str() {
                Some(n) if !n.is_empty() && n != next => next = n.to_owned(),
                _ => return Ok(out),
            }
        }
    }

    async fn find(&self, id: &str) -> Result<Value> {
        let gone = || Error::NotFound(format!("sandbox {id} not found"));
        if !name_ok(id) {
            return Err(gone());
        }
        let tags = [(MANAGER, self.manager.as_str()), (SANDBOX, id)];
        self.listed(&tags)
            .await?
            .into_iter()
            .next()
            .ok_or_else(gone)
    }

    /// The machine once no change to it is under way: it takes one at a time.
    async fn settled(&self, id: &str) -> Result<Value> {
        let m = self.find(id).await?;
        let Some(op) = m["operationId"].as_str().filter(|o| !o.is_empty()) else {
            return Ok(m);
        };
        // How it ended shows in the machine's state.
        if let Err(e) = self.ended(op).await {
            tracing::debug!("instabox: {id}: {e}");
        }
        self.find(id).await
    }

    async fn running(&self, id: &str) -> Result<Value> {
        let m = self.settled(id).await?;
        match read(id, &m).state {
            State::Running => Ok(m),
            _ => Err(Error::transient(format!("{id} is not running"))),
        }
    }

    /// Waits for a change to end well.
    async fn ended(&self, operation: &str) -> Result<()> {
        let path = format!("/v1/operations/{}", part(&json!(operation))?);
        let until = Instant::now() + CHANGING;
        loop {
            let req = self.request(Method::GET, &path, &[("wait", "25s")]);
            let op = self.json(req).await?;
            match op["state"].as_str() {
                Some("succeeded") => return Ok(()),
                Some("failed") => {
                    let e = &op["error"];
                    let status = if e["retryable"] == true { 503 } else { 400 };
                    return Err(refused(status, e, None));
                }
                _ if Instant::now() > until => {
                    return Err(Error::transient("InstaBox is still working on the machine"));
                }
                // The wait is the server's; this is for one that answers at once.
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    }

    /// Makes a change and waits for it.
    async fn act(&self, req: RequestBuilder) -> Result<()> {
        let op = self.json(req).await?;
        self.ended(&part(&op["id"])?).await
    }

    async fn patch(&self, m: &Value, body: Value) -> Result<()> {
        let req = self.change(Method::PATCH, &path(m, "")?).json(&body);
        self.json(req).await.map(drop)
    }

    /// Has a machine that runs pause `run` from now. On the free plan InstaBox sets the end.
    async fn end_in(&self, m: &Value, run: Duration) -> Result<Option<SystemTime>> {
        if m["free"] == true {
            return Ok(ends(m));
        }
        let now = SystemTime::now();
        let since = time(&m["runStartedAt"]).unwrap_or(now);
        let ran = now.duration_since(since).unwrap_or_default();
        let minutes = (ran + run).as_secs().div_ceil(60).max(1);
        self.patch(m, json!({ "maxRunMinutes": minutes })).await?;
        Ok(Some(since + Duration::from_secs(minutes * 60)))
    }

    async fn run(&self, m: &Value, exec: &Exec<'_>) -> Result<Output> {
        let script = shell::whole(exec.script);
        let sudo = if exec.root { "sudo -n " } else { "" };
        let sh = shell::sh_stdin(script.len());
        let limit = exec.limit.as_secs().clamp(1, MAX_EXEC);
        let req = self
            .request(Method::POST, &path(m, "/exec")?, &[])
            .header("x-instabox-exec-keepalive", "1")
            .timeout(Duration::from_secs(limit + 60))
            .json(&json!({
                "cmd": format!("exec {sudo}{sh} 2>&1"),
                "stdin": script,
                "timeoutSeconds": limit,
                "noHistory": true,
            }));
        let got = self.json(req).await?;
        // An error after the answer began.
        if got["error"].is_object() {
            let status = got["status"].as_u64().unwrap_or(503) as u16;
            return Err(refused(status, &got["error"], None));
        }
        if got["timedOut"] == true {
            return Err(Error::transient("the command timed out"));
        }
        let code = got["exitCode"]
            .as_i64()
            .ok_or_else(|| Error::transient("the command reported no exit code"))?;
        // simplify: the API keeps the first 1 MiB, so the end of a longer output is missing.
        // Reading it as a stream (`Accept: text/event-stream`) would lift that.
        let text = got["stdout"].as_str().unwrap_or_default();
        Ok(Output::last(code as i32, text))
    }

    async fn write(&self, m: &Value, to: &str, mode: u32, body: Vec<u8>) -> Result<()> {
        let to = match to.starts_with('/') {
            true => to.to_owned(),
            false => format!("{HOME}/{to}"),
        };
        let mode = format!("{mode:04o}");
        let query = [("path", &*to), ("mode", &mode), ("parents", "true")];
        let req = self
            .request_by(&self.ws, Method::PUT, &path(m, "/files")?, &query)
            .header("content-type", "application/octet-stream")
            .timeout(Duration::from_secs(1800))
            .body(body);
        self.json(req).await.map(drop)
    }

    fn key_of(&self, m: &Value) -> Result<String> {
        Ok(format!("{}/{}", self.base, part(&m["id"])?))
    }
}

/// An id, as part of a path.
fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn part(id: &Value) -> Result<String> {
    let id = id.as_str().filter(|i| plain(i));
    id.map(str::to_owned)
        .ok_or_else(|| Error::transient("a response had no ID"))
}

fn path(m: &Value, what: &str) -> Result<String> {
    Ok(format!("/v1/machines/{}{what}", part(&m["id"])?))
}

fn random() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source");
    recur_base::hex(b)
}

fn time(v: &Value) -> Option<SystemTime> {
    let t = chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?;
    let ms = u64::try_from(t.timestamp_millis()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
}

/// When a machine that runs pauses at the latest; `None` has no end.
fn ends(m: &Value) -> Option<SystemTime> {
    let run = m["maxRunMinutes"].as_u64()?;
    Some(time(&m["runStartedAt"])? + Duration::from_secs(run * 60))
}

fn read(id: &str, m: &Value) -> Sandbox {
    let state = match m["state"].as_str().unwrap_or_default() {
        "running" if m["runtime"]["ready"] == true => State::Running,
        "stopping" | "suspending" => State::Stopping,
        // Starting one that failed says why.
        "stopped" | "suspended" | "error" => State::Asleep,
        "deleting" | "deleted" => State::Lost,
        _ => State::Starting,
    };
    let labels = m["metadata"].as_object().into_iter().flatten();
    Sandbox {
        id: id.to_owned(),
        state,
        expires: ends(m).filter(|_| state == State::Running),
        labels: labels
            .filter(|(k, _)| *k != MANAGER && *k != SANDBOX)
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
            .collect(),
    }
}

/// The API's outbound policy, which allows names through the machine's DNS.
fn policy(n: &Network) -> Value {
    match &n.access {
        Access::Open => json!({ "outbound": "open" }),
        Access::Closed => json!({ "outbound": "restricted" }),
        Access::Only(d) => json!({ "outbound": "restricted", "allowDomains": d }),
    }
}

/// An error of the API, in words that say what it means.
fn refused(status: u16, e: &Value, after: Option<u64>) -> Error {
    let said = e["message"].as_str().unwrap_or_default().trim();
    let message = match said.is_empty() {
        true => format!("InstaBox returned HTTP {status}"),
        false => format!("{} ({status})", said.trim_end_matches('.')),
    };
    let retry_after = e["retryAfterSeconds"]
        .as_u64()
        .or(after)
        .map(Duration::from_secs);
    let code = e["code"].as_str().unwrap_or_default();
    match (status, code) {
        (401, _) => Error::Auth(format!(
            "{message}\n\nThe API key is wrong, expired or revoked. Create a new one at {DASHBOARD}/api-keys and save it here."
        )),
        (_, "missing_scope") => Error::Auth(format!(
            "{message}\n\nThe API key is restricted. Create one with full access at {DASHBOARD}/api-keys and save it here."
        )),
        (402 | 403, _) | (_, "spec_not_allowed") => Error::quota(format!(
            "{message}\n\nThe workspace's plan or billing doesn't allow this. Check Billing at {DASHBOARD}, then try again."
        )),
        (404, _) => Error::NotFound(message),
        (_, "machine_cooldown") => Error::Quota {
            message: format!(
                "{message}\n\nThe machine reached its longest run, and InstaBox lets it start again only after a while. Pro and higher plans have no such wait."
            ),
            retry_after,
        },
        (429, "quota_exceeded" | "concurrency_limit") if e["retryable"] != true => {
            Error::quota(format!(
                "{message}\n\nThe workspace is at its plan's limit, including machines Recur didn't start (the free plan has one machine, running or not). Delete some, or upgrade at {DASHBOARD}."
            ))
        }
        (429, _) => Error::Quota {
            message,
            retry_after: retry_after.or(Some(Duration::from_secs(5))),
        },
        (507, _) => Error::quota(format!("{message}\n\nThe sandbox's disk is full.")),
        (408 | 500.., _) | (_, "operation_conflict" | "machine_not_running") => Error::Transient {
            message,
            retry_after,
        },
        _ => Error::Rejected(message),
    }
}

#[async_trait]
impl Driver for Instabox {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: true,
            keeps_disk: true,
            max_run: None,
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            // Only one that paused by itself, and not one that was put to sleep.
            wakes_on_dial: false,
            snapshots: true,
            // Nothing uses it once its host ended, and then it pauses.
            stops_when_done: true,
        }
    }

    async fn check(&self) -> Result<Account> {
        let w = self.workspace().await?;
        let ours = self.list().await?;
        let tier = w["tier"].as_str().unwrap_or("unknown");
        let free = tier == "free";
        let most = match free {
            true => &w["limits"]["freeSandboxes"],
            false => &w["limits"]["maxRunning"],
        };
        let name = w["name"].as_str().unwrap_or("for this API key");
        Ok(Account {
            name: format!("InstaBox workspace {name} ({tier} plan)"),
            arch: "amd64",
            running: ours.iter().filter(|s| s.state == State::Running).count(),
            max_running: most.as_u64().filter(|n| *n > 0).map(|n| n as usize),
            // The free plan's machine is never billed.
            prices: if free { Vec::new() } else { PRICES.to_vec() },
            prices_url: "https://instabox.sh/docs/pricing",
            no_vms: false,
        })
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        let id = spec.name.as_str();
        match self.settled(id).await {
            Ok(m) => {
                return match read(id, &m).state {
                    State::Asleep => self.wake(id, spec.max_run).await,
                    State::Running if ends(&m).is_none() => {
                        self.end_in(&m, spec.max_run).await?;
                        self.describe(id).await
                    }
                    _ => Ok(read(id, &m)),
                };
            }
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let mut metadata: HashMap<&str, &str> = spec
            .labels
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        metadata.extend([(MANAGER, self.manager.as_str()), (SANDBOX, id)]);
        let env: HashMap<&str, &str> = spec
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut body = json!({
            "name": format!("recur-{id}"),
            "metadata": metadata,
            "env": env,
            // A person's own secrets at InstaBox stay out of it.
            "vault": false,
        });
        if spec.network.access != Access::Open {
            body["networkPolicy"] = policy(&spec.network);
        }
        // A snapshot keeps the size it was saved at. One of a person's own is an image here.
        let from = match &spec.source {
            Source::Snapshot(s) => Some(("snapshotId", s)),
            Source::Image(s) if s.starts_with("sn_") => Some(("snapshotId", s)),
            Source::Image(t) => Some(("templateId", t)),
            Source::Default => None,
        };
        if let Some((k, v)) = from {
            body[k] = v.as_str().into();
        }
        if from.is_none_or(|(k, _)| k == "templateId") {
            let w = self.workspace().await?;
            let sizes = w["allowedSpecs"].as_array().into_iter().flatten();
            let sizes: Vec<Size> = sizes
                .filter_map(|s| {
                    Some(Size {
                        cpus: s["vcpus"].as_u64()? as u32,
                        memory_mb: s["memMiB"].as_u64()? as u32,
                    })
                })
                .collect();
            let size = fit(spec.size, &sizes).unwrap_or_else(|| given(spec.size));
            body["vcpus"] = size.cpus.into();
            body["memMiB"] = size.memory_mb.into();
        }
        let req = self.change(Method::POST, "/v1/machines").json(&body);
        self.act(req).await?;
        let m = self.find(id).await?;
        self.end_in(&m, spec.max_run).await?;
        self.describe(id).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        Ok(read(id, &self.find(id).await?))
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let all = self.listed(&[(MANAGER, &self.manager)]).await?;
        Ok(all
            .iter()
            .filter_map(|m| {
                let id = m["metadata"][SANDBOX].as_str().filter(|i| name_ok(i))?;
                Some(read(id, m))
            })
            .collect())
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        let m = self.running(id).await?;
        let want = SystemTime::now() + by;
        match ends(&m).filter(|end| *end >= want) {
            Some(end) => Ok(end),
            None => Ok(self.end_in(&m, by).await?.unwrap_or(want)),
        }
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let m = self.settled(id).await?;
        if read(id, &m).state == State::Asleep {
            return Ok(());
        }
        let req = self.change(Method::POST, &path(&m, "/suspend")?);
        match self.act(req).await {
            // It paused meanwhile by itself.
            Err(_) if self.describe(id).await?.state == State::Asleep => Ok(()),
            done => done,
        }
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let mut m = self.settled(id).await?;
        match read(id, &m).state {
            State::Running => {}
            State::Lost => return Err(Error::Gone(format!("{id} is being deleted"))),
            _ => {
                // Resumes a paused one, too.
                self.act(self.change(Method::POST, &path(&m, "/start")?))
                    .await?;
                m = self.find(id).await?;
            }
        }
        self.end_in(&m, run).await?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let m = match self.settled(id).await {
            Ok(m) => m,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let req = self
            .change(Method::DELETE, &path(&m, "")?)
            .header("x-confirm-delete", part(&m["id"])?);
        match self.act(req).await {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let key = self.key_of(&m)?;
        tokens().remove(&key);
        relay::close(&key);
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let m = self.running(id).await?;
        let (key, ports) = (self.key_of(&m)?, path(&m, "/ports")?);
        let all = self.json(self.request(Method::GET, &ports, &[])).await?;
        let all = all["ports"].as_array().into_iter().flatten();
        let there = all.into_iter().find(|p| p["port"] == PORT).cloned();
        let held = tokens().get(&key).cloned();
        // Another publication than the one whose token is here takes a new token.
        let (port, token) = match (there, held) {
            (Some(p), Some((of, token))) if p["id"] == *of && p["access"] == "private" => {
                (p, token)
            }
            _ => {
                let body = json!({
                    "port": PORT, "name": "Recur", "access": "private", "rotateToken": true,
                });
                let req = self.request(Method::POST, &ports, &[]).json(&body);
                let p = self.json(req).await?;
                let token = p["token"]
                    .as_str()
                    .ok_or_else(|| Error::transient("the private port came without its token"))?
                    .to_owned();
                tokens().insert(key.clone(), (part(&p["id"])?, token.clone()));
                (p, token)
            }
        };
        let url = port["url"].as_str().unwrap_or_default();
        let url = url.trim_end_matches('/').to_owned();
        if !(url.starts_with("https://") || cfg!(test) && url.starts_with("http://")) {
            return Err(Error::Rejected(
                "InstaBox gave the sandbox's port no https:// URL".into(),
            ));
        }
        let headers = vec![("authorization", format!("Bearer {token}"))];
        Ok(Dial {
            address: format!(
                "ws://127.0.0.1:{}",
                relay::open(&self.ws, key, url, headers)?
            ),
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        let m = self.settled(id).await?;
        self.patch(&m, json!({ "networkPolicy": policy(network) }))
            .await
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        let m = self.running(id).await?;
        // A snapshot of a running machine lacks what is not on its disk yet.
        let sync = Exec {
            script: "sync",
            root: false,
            limit: Duration::from_secs(120),
        };
        self.run(&m, &sync).await?;
        // One that pauses before its disk is copied fails the snapshot.
        self.extend(id, SAVING).await?;
        let body = json!({ "name": format!("recur-{id}-{}", &random()[..8]) });
        let req = self.change(Method::POST, &path(&m, "/snapshots")?);
        let mut got = self.json(req.json(&body)).await?;
        let snapshot = part(&got["id"])?;
        let until = Instant::now() + SAVING;
        let why = loop {
            match got["status"].as_str() {
                Some("ready") => return Ok(snapshot),
                Some("failed") => {
                    let why = got["error"].as_str().unwrap_or("no reason given");
                    break Error::Rejected(format!("the snapshot failed: {why}"));
                }
                _ if Instant::now() > until => {
                    break Error::transient("InstaBox is still saving the snapshot");
                }
                _ => tokio::time::sleep(self.poll).await,
            }
            let at = format!("/v1/snapshots/{snapshot}");
            match self.json(self.request(Method::GET, &at, &[])).await {
                Ok(s) => got = s,
                Err(Error::Transient { .. }) => {}
                Err(e) => break e,
            }
        };
        if let Err(e) = self.delete_snapshot(&snapshot).await {
            tracing::info!("instabox: {snapshot}: {e}");
        }
        Err(why)
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        let snapshot = part(&json!(snapshot))?;
        let req = self
            .change(Method::DELETE, &format!("/v1/snapshots/{snapshot}"))
            .header("x-confirm-delete", &snapshot);
        match self.json(req).await {
            Ok(_) | Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let m = self.running(id).await?;
        self.run(&m, &exec).await
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let m = self.running(id).await?;
        for f in files {
            self.write(&m, &f.path, f.mode, f.content.clone()).await?;
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let m = self.running(id).await?;
        let bytes = tokio::fs::read(from).await.map_err(Error::transient)?;
        self.write(&m, path, 0o600, bytes).await
    }
}

#[cfg(test)]
mod tests;
