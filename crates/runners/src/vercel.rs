//! Sandboxes at Vercel, over its REST API.
//!
//! Paths and bodies are those of <https://openapi.vercel.sh> (read 2026-11-24); what is only in the
//! prose of <https://vercel.com/docs/sandbox> or only in its SDK's source
//! (<https://github.com/vercel/sandbox>) says so here. No account was at hand: what could not be
//! verified is in `docs/places.md`.
//!
//! A sandbox there is a name; each run of it is a session with an id of its own. Stopping saves the
//! filesystem in a snapshot and resuming restores it, without processes. The port's URL is public,
//! so the host's own device tokens are what keeps others out.

#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod live;

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Value, json};

use crate::Secret;
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Price, Result,
    Sandbox, Size, Source, Spec, State, name_ok,
};
use crate::provision::PORT;
use crate::shell;

/// Ubuntu 26.04 with Node.js, git, gh and the agent CLIs (docs: Images).
const IMAGE: &str = "vcr.vercel.com/vercel/sandbox/universal:latest";
const MANAGER: &str = "recur-manager";
const SANDBOX: &str = "recur-sandbox";
const DAY: Duration = Duration::from_secs(24 * 3600);
const MAX_TEXT: usize = 64 << 10;
/// Saving a filesystem when a session ends.
const STOPPING: Duration = Duration::from_secs(300);

/// The rates of the default region `iad1`, Pro plan.
const PRICES: &[Price] = &[
    Price {
        what: "Active CPU",
        usd: 0.128,
        per: "hour",
    },
    Price {
        what: "Provisioned Memory",
        usd: 0.0212,
        per: "GB-hour",
    },
    Price {
        what: "Sandbox Creations",
        usd: 0.60,
        per: "1M",
    },
    Price {
        what: "Snapshot Storage",
        usd: 0.08,
        per: "GB-month",
    },
];

pub struct Vercel {
    base: String,
    token: Secret,
    team: String,
    project: String,
    manager: String,
    image: String,
    client: reqwest::Client,
}

/// What a box of a size is given, and paid for: one vCPU or an even number of them, with 2048 MB
/// each (docs: Active CPU).
pub fn given(size: Size) -> Size {
    let vcpus = size.cpus.max(size.memory_mb.div_ceil(2048)).max(1);
    let vcpus = match vcpus {
        1 => 1,
        n => n.next_multiple_of(2),
    };
    Size {
        cpus: vcpus,
        memory_mb: vcpus * 2048,
    }
}

impl Vercel {
    /// An access token with the team and project it may use (docs: Authentication). `manager` tags
    /// everything made: its machine id will do.
    pub fn new(token: Secret, team: &str, project: &str, manager: &str) -> Result<Self> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if !plain(team) || !plain(project) || !plain(manager) {
            return Err(Error::Rejected(
                "not a valid team, project or Manager ID".into(),
            ));
        }
        Ok(Self {
            base: "https://api.vercel.com".into(),
            token,
            team: team.to_owned(),
            project: project.to_owned(),
            manager: manager.to_owned(),
            image: IMAGE.to_owned(),
            client: recur_http::client(|b| {
                b.connect_timeout(Duration::from_secs(30))
                    .read_timeout(Duration::from_secs(120))
                    .redirect(reqwest::redirect::Policy::none())
            }),
        })
    }

    fn name(&self, id: &str) -> Result<String> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        let manager: String = self.manager.chars().take(12).collect();
        let manager = manager.replace('.', "_");
        Ok(format!("recur-{manager}-{id}"))
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> reqwest::RequestBuilder {
        let mut url = url::Url::parse(&format!("{}{path}", self.base)).expect("a fixed URL");
        url.query_pairs_mut()
            .append_pair("teamId", &self.team)
            .extend_pairs(query);
        self.client
            .request(method, url)
            .bearer_auth(self.token.expose())
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let res = req
            .send()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        match res.status().is_success() {
            true => Ok(res),
            false => Err(refused(res).await),
        }
    }

    async fn json(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let req = req.timeout(Duration::from_secs(120));
        let res = self.send(req).await?;
        res.json()
            .await
            .map_err(|e| Error::transient(e.without_url()))
    }

    /// `{sandbox, session, routes}`. `resume` starts a session when none runs.
    async fn get(&self, id: &str, resume: bool) -> Result<Value> {
        let path = format!("/v2/sandboxes/{}", self.name(id)?);
        let resume = if resume { "true" } else { "false" };
        let query = [("projectId", &*self.project), ("resume", resume)];
        let got = self.json(self.request(Method::GET, &path, &query)).await?;
        self.mine(&got["sandbox"], id)?;
        Ok(got)
    }

    fn mine(&self, sandbox: &Value, id: &str) -> Result<()> {
        match sandbox["tags"][MANAGER] == *self.manager && sandbox["tags"][SANDBOX] == *id {
            true => Ok(()),
            false => Err(Error::Rejected(format!("{id} belongs to another Manager"))),
        }
    }

    /// The running session's path.
    async fn session(&self, id: &str) -> Result<String> {
        let got = self.get(id, false).await?;
        match read(id, &got).state {
            State::Running => {}
            State::Lost => return Err(Error::Gone(format!("{id} is lost"))),
            _ => return Err(Error::transient(format!("{id} is not running"))),
        }
        path_of(&got["session"])
    }

    fn body(&self, spec: &Spec) -> Result<Value> {
        let size = given(spec.size);
        let mut tags: serde_json::Map<String, Value> = spec
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        tags.insert(MANAGER.into(), self.manager.clone().into());
        tags.insert(SANDBOX.into(), spec.name.clone().into());
        let env: serde_json::Map<String, Value> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        let mut body = json!({
            "name": self.name(&spec.name)?,
            "projectId": self.project,
            "ports": [PORT],
            "timeout": spec.max_run.as_millis() as u64,
            "resources": { "vcpus": size.cpus, "memory": size.memory_mb },
            "persistent": true,
            // A sleeping box is kept until it is deleted; v4's default is a week.
            "snapshotExpiration": 0,
            "keepLastSnapshots": { "count": 1, "expiration": 0, "deleteEvicted": true },
            "networkPolicy": policy(&spec.network),
            "env": env,
            "tags": tags,
        });
        if let Some(r) = &spec.region {
            body["region"] = r.as_str().into();
        }
        match &spec.source {
            Source::Default => body["image"] = self.image.as_str().into(),
            Source::Image(i) => body["image"] = i.as_str().into(),
            Source::Snapshot(s) => {
                body["source"] = json!({ "type": "snapshot", "snapshotId": s });
            }
        }
        Ok(body)
    }

    /// Runs a command to its end.
    async fn command(&self, session: &str, exec: &Exec<'_>) -> Result<Output> {
        let body = json!({
            "command": "/bin/sh",
            "args": ["-c", exec.script],
            "sudo": exec.root,
            "wait": true,
            "logs": true,
            "timeout": exec.limit.as_millis() as u64,
        });
        let path = format!("{session}/cmd");
        let req = self.request(Method::POST, &path, &[]).json(&body);
        // The stream is silent while a command is.
        let req = req.timeout(exec.limit + Duration::from_secs(60));
        let mut res = self.send(req).await?;
        let (mut line, mut text, mut id, mut code) = (Vec::new(), String::new(), None, None);
        let mut take = |line: &[u8]| {
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                return;
            };
            if let Some(i) = v["command"]["id"].as_str() {
                id = Some(i.to_owned());
                code = v["command"]["exitCode"].as_i64();
            } else if let Some(t) = v["data"].as_str() {
                text.push_str(t);
                if text.len() > 2 * MAX_TEXT {
                    text = cut(&text).to_owned();
                }
            }
        };
        // A stream that broke off is asked for its end below.
        while let Ok(Some(chunk)) = res.chunk().await {
            for &b in &chunk {
                if b == b'\n' {
                    take(&line);
                    line.clear();
                } else {
                    line.push(b);
                }
            }
        }
        take(&line);
        if code.is_none() {
            let id = id.ok_or_else(|| Error::transient("the command returned no ID"))?;
            let path = format!("{session}/cmd/{}", plain(&id)?);
            let req = self.request(Method::GET, &path, &[("wait", "true")]);
            code = self.json(req).await?["command"]["exitCode"].as_i64();
        }
        let code =
            code.ok_or_else(|| Error::transient("the command didn't report an exit code"))?;
        Ok(Output {
            code: code as i32,
            text: cut(&text).to_owned(),
        })
    }

    /// Unpacks an archive of `dir` in the home folder.
    async fn unpack(&self, session: &str, dir: &Path) -> Result<()> {
        let out = tokio::process::Command::new("tar")
            // macOS's tar would add its own entries for extended attributes.
            .env("COPYFILE_DISABLE", "1")
            .args(["-czf", "-", "-C"])
            .arg(dir)
            .arg(".")
            .output()
            .await
            .map_err(Error::transient)?;
        if !out.status.success() {
            return Err(Error::transient(String::from_utf8_lossy(&out.stderr)));
        }
        let path = format!("{session}/fs/write");
        let req = self
            .request(Method::POST, &path, &[])
            .header("content-type", "application/gzip")
            .timeout(Duration::from_secs(1800))
            .body(out.stdout);
        self.send(req).await.map(|_| ())
    }

    /// Puts files under a folder of their own, then where they go: whose they are after unpacking
    /// is not documented.
    async fn place(&self, id: &str, files: &[(&str, u32)], local: &Path) -> Result<()> {
        let session = self.session(id).await?;
        self.unpack(&session, local).await?;
        let own = Exec {
            script: "[ ! -e .recur-put ] || chown -R --reference=. .recur-put",
            root: true,
            limit: Duration::from_secs(60),
        };
        done(self.command(&session, &own).await?)?;
        let mut script = "umask 077\nin=$PWD/.recur-put; cd \"${HOME:-.}\" || exit 1\n".to_owned();
        for (i, (path, mode)) in files.iter().enumerate() {
            let vars = shell::vars(&[("path", path), ("mode", &format!("{mode:o}"))]);
            script += &vars.ok_or_else(|| Error::Rejected("a path contains a NUL byte".into()))?;
            script += &format!(
                "mkdir -p -- \"$(dirname -- \"$path\")\" && chmod \"$mode\" \"$in/{i}\" && mv -f -- \"$in/{i}\" \"$path\" || exit 1\n"
            );
        }
        script += "rm -rf \"$in\"";
        let exec = Exec {
            script: &script,
            root: false,
            limit: Duration::from_secs(120),
        };
        done(self.command(&session, &exec).await?)
    }

    async fn asleep(&self, id: &str) -> Result<()> {
        let until = Instant::now() + STOPPING;
        loop {
            match read(id, &self.get(id, false).await?).state {
                State::Asleep => return Ok(()),
                State::Lost => return Err(Error::Gone(format!("{id} is lost"))),
                _ if Instant::now() > until => {
                    return Err(Error::transient(format!("{id} is still stopping")));
                }
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }
}

fn done(out: Output) -> Result<()> {
    match out.code {
        0 => Ok(()),
        _ if out.text.contains("No space left") => Err(Error::quota(out.text.trim())),
        _ => Err(Error::Rejected(out.text.trim().to_owned())),
    }
}

fn cut(text: &str) -> &str {
    let mut from = text.len().saturating_sub(MAX_TEXT);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// An id of an answer, as part of a path.
fn plain(id: &str) -> Result<&str> {
    let ok = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
    match ok {
        true => Ok(id),
        false => Err(Error::transient("a response had no ID")),
    }
}

fn path_of(session: &Value) -> Result<String> {
    let id = plain(session["id"].as_str().unwrap_or_default())?;
    Ok(format!("/v2/sandboxes/sessions/{id}"))
}

fn ms(v: &Value) -> Option<SystemTime> {
    Some(SystemTime::UNIX_EPOCH + Duration::from_millis(v.as_f64()? as u64))
}

/// `{sandbox, session}` as the trait has it; a list has no sessions.
fn read(id: &str, got: &Value) -> Sandbox {
    let (sandbox, session) = (&got["sandbox"], &got["session"]);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let state = match (&*text(&sandbox["status"]), &*text(&session["status"])) {
        ("stopping", _) | (_, "stopping" | "snapshotting") => State::Stopping,
        ("running", "pending") => State::Starting,
        ("running", "" | "running") => State::Running,
        // What a later session starts from (docs: Persistence).
        _ if sandbox["currentSnapshotId"].is_string() => State::Asleep,
        _ => State::Lost,
    };
    let labels = sandbox["tags"].as_object().into_iter().flatten();
    Sandbox {
        id: id.to_owned(),
        state,
        expires: ms(&sandbox["expiresAt"]).filter(|_| state == State::Running),
        labels: labels
            .filter(|(k, _)| *k != MANAGER && *k != SANDBOX)
            .map(|(k, v)| (k.clone(), text(v)))
            .collect(),
    }
}

/// The `networkPolicy` of the API (docs: Firewall).
fn policy(n: &Network) -> Value {
    match &n.access {
        Access::Open => json!({ "mode": "allow-all" }),
        Access::Only(d) if !d.is_empty() => {
            let allow: serde_json::Map<String, Value> =
                d.iter().map(|d| (d.clone(), json!([]))).collect();
            json!({ "allow": allow })
        }
        _ => json!({ "mode": "deny-all" }),
    }
}

/// An answer that is no success. Codes beside the status are from the SDK's source.
async fn refused(res: reqwest::Response) -> Error {
    let status = res.status().as_u16();
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    let body: Value = res.json().await.unwrap_or_default();
    let code = body["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let said = body["error"]["message"].as_str().unwrap_or_default();
    let message = match said.is_empty() {
        true => format!("Vercel returned HTTP {status}"),
        false => format!("Vercel: {said} ({status})"),
    };
    let transient = |message| Error::Transient {
        message,
        retry_after,
    };
    match (status, &*code) {
        (401 | 403, _) => Error::Auth(message),
        (404, _) => Error::NotFound(message),
        (410, "snapshot_not_found") => Error::Gone(message),
        // The session ended meanwhile, or is on its way.
        (410, _) | (422, "sandbox_stopping" | "sandbox_snapshotting") => transient(message),
        (409, _) | (408, _) | (500.., _) => transient(message),
        (402, _) => Error::quota(message),
        (429, _) => Error::Quota {
            message,
            retry_after,
        },
        _ => Error::Rejected(message),
    }
}

#[async_trait]
impl Driver for Vercel {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: false,
            keeps_disk: true,
            // Of a session; 45 minutes on the Hobby plan (docs: Runtime limits).
            max_run: Some(DAY),
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            wakes_on_dial: false,
            snapshots: true,
            // Nothing in the box may stop it, and the API's key stays out.
            stops_when_done: false,
        }
    }

    async fn check(&self) -> Result<Account> {
        let running = self.list().await?;
        Ok(Account {
            name: format!("Vercel project {}", self.project),
            arch: "amd64",
            running: running.iter().filter(|s| s.state == State::Running).count(),
            max_running: None,
            prices: PRICES.to_vec(),
            no_vms: false,
            prices_url: "https://vercel.com/docs/sandbox/pricing",
        })
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        match self.get(&spec.name, true).await {
            Ok(got) => return Ok(read(&spec.name, &got)),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let req = self.request(Method::POST, "/v4/sandboxes", &[]);
        match self.json(req.json(&self.body(spec)?)).await {
            Ok(got) => Ok(read(&spec.name, &got)),
            // Its name is taken: by a call like this one whose answer was lost.
            Err(e @ (Error::Transient { .. } | Error::Rejected(_))) => {
                match self.get(&spec.name, true).await {
                    Ok(got) => Ok(read(&spec.name, &got)),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        Ok(read(id, &self.get(id, false).await?))
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let tag = format!("{MANAGER}:{}", self.manager);
        let mut out = Vec::new();
        let mut cursor = String::new();
        loop {
            let mut query = vec![("project", &*self.project), ("limit", "50"), ("tags", &tag)];
            if !cursor.is_empty() {
                query.push(("cursor", &cursor));
            }
            let page = self
                .json(self.request(Method::GET, "/v2/sandboxes", &query))
                .await?;
            for s in page["sandboxes"].as_array().into_iter().flatten() {
                if let Some(id) = s["tags"][SANDBOX].as_str()
                    && self.mine(s, id).is_ok()
                    // Pages of a list that changes may repeat a row.
                    && !out.iter().any(|o: &Sandbox| o.id == id)
                {
                    out.push(read(id, &json!({ "sandbox": s })));
                }
            }
            match page["pagination"]["next"].as_str() {
                Some(next) if next != cursor => cursor = next.to_owned(),
                _ => return Ok(out),
            }
        }
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        let got = self.get(id, false).await?;
        let path = path_of(&got["session"])?;
        let s = read(id, &got);
        let Some(now) = s.expires else {
            return Err(Error::transient(format!("{id} is not running")));
        };
        let more = (SystemTime::now() + by)
            .duration_since(now)
            .unwrap_or_default();
        // The API takes a second or more.
        if more < Duration::from_secs(1) {
            return Ok(now);
        }
        let body = json!({ "duration": more.as_millis() as u64 });
        let req = self.request(Method::POST, &format!("{path}/extend-timeout"), &[]);
        match self.json(req.json(&body)).await {
            Ok(got) => {
                let s = &got["session"];
                let run = Duration::from_millis(s["timeout"].as_f64().unwrap_or_default() as u64);
                Ok(ms(&s["startedAt"]).map_or(now + more, |t| t + run))
            }
            // Past the plan's longest session.
            Err(Error::Rejected(m)) => Err(Error::quota(m)),
            Err(e) => Err(e),
        }
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let got = self.get(id, false).await?;
        if matches!(read(id, &got).state, State::Running | State::Starting) {
            let path = format!("{}/stop", path_of(&got["session"])?);
            match self.json(self.request(Method::POST, &path, &[])).await {
                // It ended by itself meanwhile.
                Ok(_) | Err(Error::Transient { .. } | Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.asleep(id).await
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let got = self.get(id, false).await?;
        match read(id, &got).state {
            State::Running | State::Starting => {
                self.extend(id, run).await?;
            }
            State::Stopping => return Err(Error::transient(format!("{id} is stopping"))),
            State::Lost => return Err(Error::Gone(format!("{id}'s disk no longer exists"))),
            State::Asleep => {
                // What the next session may run; it keeps its other settings.
                let path = format!("/v2/sandboxes/{}", self.name(id)?);
                let query = [("projectId", &*self.project)];
                let req = self.request(Method::PATCH, &path, &query);
                let body = json!({ "timeout": run.as_millis() as u64 });
                self.json(req.json(&body)).await?;
            }
        }
        Ok(read(id, &self.get(id, true).await?))
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let name = self.name(id)?;
        // Gone already it may have left its snapshots: by a call whose answer was lost.
        match self.get(id, false).await {
            Ok(_) | Err(Error::NotFound(_) | Error::Gone(_)) => {}
            Err(e) => return Err(e),
        }
        // Those of sleeping go with it. One taken by `snapshot` is what other boxes start from,
        // which is why `deleteOrphanSnapshots` is not used.
        let query = [
            ("project", &*self.project),
            ("name", &name),
            ("limit", "50"),
        ];
        let path = "/v2/sandboxes/snapshots";
        let snapshots = match self.json(self.request(Method::GET, path, &query)).await {
            Err(Error::NotFound(_)) => Value::Null,
            found => found?,
        };
        let query = [("projectId", &*self.project)];
        let path = format!("/v2/sandboxes/{name}");
        match self.json(self.request(Method::DELETE, &path, &query)).await {
            Ok(_) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        for s in snapshots["snapshots"].as_array().into_iter().flatten() {
            if s["creationMethod"] == "automatic"
                && let Some(s) = s["id"].as_str()
            {
                self.delete_snapshot(s).await?;
            }
        }
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let got = self.get(id, false).await?;
        if read(id, &got).state != State::Running {
            return Err(Error::transient(format!("{id} is not running")));
        }
        let routes = got["routes"].as_array();
        let route = routes
            .into_iter()
            .flatten()
            .find(|r| r["port"].as_f64() == Some(f64::from(PORT)));
        let url = route.and_then(|r| r["url"].as_str()).unwrap_or_default();
        let host = url.strip_prefix("https://").map(|h| ("wss", h));
        #[cfg(any(test, feature = "testing"))]
        let host = host.or(url.strip_prefix("http://").map(|h| ("ws", h)));
        let (scheme, host) = host.ok_or_else(|| Error::transient(format!("{id} has no route")))?;
        Ok(Dial {
            address: format!("{scheme}://{}", host.trim_end_matches('/')),
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        let got = self.get(id, false).await?;
        let body = policy(network);
        // On a session first, so that a failure leaves nothing saved that does not hold. The
        // session's update is saved for later ones too (docs: Live updates).
        if matches!(read(id, &got).state, State::Running | State::Starting) {
            let path = format!("{}/network-policy", path_of(&got["session"])?);
            let req = self.request(Method::POST, &path, &[]);
            return self.json(req.json(&body)).await.map(|_| ());
        }
        let path = format!("/v2/sandboxes/{}", self.name(id)?);
        let query = [("projectId", &*self.project)];
        let req = self.request(Method::PATCH, &path, &query);
        let body = json!({ "networkPolicy": body });
        self.json(req.json(&body)).await.map(|_| ())
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        let path = self.session(id).await?.replacen("/v2/", "/v3/", 1);
        let req = self.request(Method::POST, &format!("{path}/snapshot"), &[]);
        let req = req.json(&json!({ "expiration": 0 })).timeout(STOPPING);
        let res = self.send(req).await?;
        let got: Value = res
            .json()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        if got["snapshot"]["status"] == "failed" {
            return Err(Error::transient("the snapshot failed"));
        }
        Ok(plain(got["snapshot"]["id"].as_str().unwrap_or_default())?.to_owned())
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        let path = format!("/v2/sandboxes/snapshots/{}", plain(snapshot)?);
        match self.json(self.request(Method::DELETE, &path, &[])).await {
            Ok(_) | Err(Error::NotFound(_) | Error::Gone(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let session = self.session(id).await?;
        self.command(&session, &exec).await
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let dir = tempfile::tempdir().map_err(Error::transient)?;
        let put = dir.path().join(".recur-put");
        std::fs::create_dir(&put).map_err(Error::transient)?;
        for (i, f) in files.iter().enumerate() {
            std::fs::write(put.join(i.to_string()), &f.content).map_err(Error::transient)?;
        }
        let files: Vec<(&str, u32)> = files.iter().map(|f| (&*f.path, f.mode)).collect();
        self.place(id, &files, dir.path()).await
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let dir = tempfile::tempdir().map_err(Error::transient)?;
        let put = dir.path().join(".recur-put");
        std::fs::create_dir(&put).map_err(Error::transient)?;
        std::fs::copy(from, put.join("0")).map_err(Error::transient)?;
        self.place(id, &[(path, 0o600)], dir.path()).await
    }
}

#[cfg(test)]
mod tests;
