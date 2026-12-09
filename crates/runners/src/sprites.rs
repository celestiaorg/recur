//! Sprites at Fly.io, over the Sprites API.
//!
//! Paths and bodies are those of <https://api.sprites.dev/openapi.json> (version 2026-01-09, read
//! 2026-12-03; `sprites/openapi.json` is that copy, and the fake server is checked against it).
//! Exec's WebSocket and the Tasks API inside a sprite are from <https://docs.fly.io/sprites>; the
//! port proxy is only in the source of `@fly/sprites` 0.2.5. No account was at hand: what could
//! not be verified is in `docs/places.md`.
//!
//! A sprite runs while something uses it and pauses about 30 seconds after, with its disk. A keeper
//! of the driver's, a service in it, holds it awake with a task until its end, or until its host
//! ended and did not come back: a host that is done ends the run. The host is reached through the
//! API's port proxy from a port on this machine's loopback, so the sprite's URL stays private and
//! nothing in the sprite sees the token.

#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod live;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use futures::{SinkExt as _, StreamExt as _};
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use crate::Secret;
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Price, Result,
    Sandbox, Size, Source, Spec, State, name_ok,
};
use crate::provision::PORT;
use crate::shell;

const MANAGER: &str = "recur-manager";
const SANDBOX: &str = "recur-sandbox";
const KEEPER: &str = "recur-keeper";
const MAX_TEXT: usize = 64 << 10;
/// A sprite pauses about 30 seconds after the last work (docs: Lifecycle).
const PAUSING: Duration = Duration::from_secs(300);

/// Pay as you go, Ashburn (fly.io/pricing, read 2026-12-03).
const PRICES: &[Price] = &[
    Price {
        what: "CPU time",
        usd: 0.0385,
        per: "CPU-hour",
    },
    Price {
        what: "Memory time",
        usd: 0.021875,
        per: "GB-hour",
    },
    Price {
        what: "Hot storage, while awake",
        usd: 0.000683,
        per: "GB-hour",
    },
    Price {
        what: "Cold storage",
        usd: 0.02,
        per: "GB-month",
    },
];

/// The keeper, in `.recur-box` of the sprite user's home with `until` and `env` beside it.
const KEEP: &str = r#"
dir=$(dirname "$0")
task() {
  curl -s -o /dev/null --max-time 10 --unix-socket /.sprite/api.sock \
    -H 'Content-Type: application/json' "$@" http://sprite/v1/tasks/recur
}
trap 'task -X DELETE; exit 0' TERM INT
task -X DELETE
seen= gone=0 next=0
while :; do
  end=$(cat "$dir/until" 2>/dev/null)
  case $end in ''|*[!0-9]*) end=0;; esac
  if [ "$end" -gt 0 ] && { [ "$(date +%s)" -ge "$end" ] || [ $gone -ge 30 ]; }; then
    pkill -TERM -x recur-host
    i=0
    while pgrep -x recur-host >/dev/null && [ $i -lt 300 ]; do i=$((i + 1)); sleep 0.1; done
    echo 0 > "$dir/until"
    task -X DELETE
    seen= gone=0 next=0
  elif [ "$end" -gt 0 ]; then
    if pgrep -x recur-host >/dev/null; then
      seen=1 gone=0
    elif [ -n "$seen" ]; then
      gone=$((gone + 1))
    fi
    if [ $next -le 0 ]; then
      task -X PUT -d '{"expire":"5m"}'
      next=30
    fi
    next=$((next - 1))
  fi
  sleep 2 &
  wait $!
done
"#;

/// What a command runs with: the variables the sprite was made with.
const ENV: &str = "[ -f \"$HOME/.recur-box/env\" ] && . \"$HOME/.recur-box/env\"\n";

#[derive(Clone)]
pub struct Sprites {
    base: String,
    token: Secret,
    manager: String,
    client: reqwest::Client,
    /// For WebSockets, which take HTTP/1.1, and are silent as long as their command is.
    ws: reqwest::Client,
}

type Socket = WebSocketStream<reqwest::Upgraded>;

/// What a sprite of a size is given, and may be paid for: eight vCPUs, and the memory Recur limits
/// it to (docs: Lifecycle, Resources).
pub fn given(size: Size) -> Size {
    Size {
        cpus: 8,
        memory_mb: size.memory_mb,
    }
}

impl Sprites {
    /// An API token of the organization whose sprites these are. `manager` tags everything made:
    /// its machine id will do.
    pub fn new(token: Secret, manager: &str) -> Result<Self> {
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
                    false => b.read_timeout(Duration::from_secs(120)),
                }
            })
        };
        Ok(Self {
            base: "https://api.sprites.dev".into(),
            token,
            manager: manager.to_ascii_lowercase().replace(['.', '_'], "-"),
            client: client(false),
            ws: client(true),
        })
    }

    fn prefix(&self) -> String {
        let m: String = self
            .manager
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(12)
            .collect();
        format!("recur-{m}-")
    }

    fn name(&self, id: &str) -> Result<String> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        Ok(format!("{}{id}", self.prefix()))
    }

    fn tags(&self, id: &str) -> [String; 2] {
        [
            format!("{MANAGER}:{}", self.manager),
            format!("{SANDBOX}:{id}"),
        ]
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> url::Url {
        let mut url = url::Url::parse(&format!("{}{path}", self.base)).expect("a fixed URL");
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.url(path, query))
            .bearer_auth(self.token.expose())
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let res = req.send().await.map_err(|e| {
            Error::transient(format!(
                "{}\n\nCan't reach the Sprites API from this computer. Run `curl -sI https://api.sprites.dev` to test the connection.",
                e.without_url()
            ))
        })?;
        match res.status().is_success() {
            true => Ok(res),
            false => Err(refused(res).await),
        }
    }

    async fn json(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let res = self.send(req.timeout(Duration::from_secs(120))).await?;
        res.json()
            .await
            .map_err(|e| Error::transient(e.without_url()))
    }

    /// A call whose answer is a stream of events or nothing: read to its end, and its error said.
    async fn call(&self, req: reqwest::RequestBuilder) -> Result<()> {
        let res = self.send(req.timeout(Duration::from_secs(120))).await?;
        let text = res
            .text()
            .await
            .map_err(|e| Error::transient(e.without_url()))?;
        let failed = text.lines().find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            (v["type"] == "error")
                .then(|| v["data"].as_str().unwrap_or("no reason given").to_owned())
        });
        match failed {
            Some(m) => Err(Error::transient(m)),
            None => Ok(()),
        }
    }

    async fn get(&self, id: &str) -> Result<Value> {
        let path = format!("/v1/sprites/{}", self.name(id)?);
        let got = self.json(self.request(Method::GET, &path, &[])).await?;
        self.mine(&got, id)?;
        Ok(got)
    }

    fn mine(&self, sprite: &Value, id: &str) -> Result<()> {
        let labels = sprite["labels"].as_array();
        let has = |l: &str| labels.into_iter().flatten().any(|x| x == l);
        match self.tags(id).iter().all(|t| has(t)) {
            true => Ok(()),
            false => Err(Error::Rejected(format!("{id} belongs to another Manager"))),
        }
    }

    /// Every sprite of this Manager, with the first page's account totals.
    async fn pages(&self) -> Result<(Vec<Sandbox>, Value)> {
        let prefix = self.prefix();
        let (mut out, mut first, mut token) = (Vec::new(), Value::Null, String::new());
        loop {
            let mut query = vec![("prefix", prefix.as_str()), ("max_results", "50")];
            if !token.is_empty() {
                query.push(("continuation_token", &token));
            }
            let page = self
                .json(self.request(Method::GET, "/v1/sprites", &query))
                .await?;
            for s in page["sprites"].as_array().into_iter().flatten() {
                let label = s["labels"].as_array().into_iter().flatten();
                let id = label.filter_map(Value::as_str).find_map(|l| {
                    l.strip_prefix(SANDBOX)?
                        .strip_prefix(':')
                        .map(str::to_owned)
                });
                if let Some(id) = id
                    && self.mine(s, &id).is_ok()
                    && !out.iter().any(|o: &Sandbox| o.id == id)
                {
                    out.push(read(&id, s));
                }
            }
            let next = page["next_continuation_token"].as_str().unwrap_or_default();
            if first.is_null() {
                first = page.clone();
            }
            match page["has_more"] == true && !next.is_empty() && next != token {
                true => token = next.to_owned(),
                false => return Ok((out, first)),
            }
        }
    }

    async fn make(&self, spec: &Spec) -> Result<()> {
        let mut labels = self.tags(&spec.name).to_vec();
        labels.extend(spec.labels.iter().map(|(k, v)| format!("{k}:{v}")));
        let body = json!({
            "name": self.name(&spec.name)?,
            "labels": labels,
            "url_settings": { "auth": "sprite" },
        });
        let req = self.request(Method::POST, "/v1/sprites", &[]).json(&body);
        match self.json(req).await {
            Ok(_) => Ok(()),
            // Its name is taken: by a call like this one whose answer was lost.
            Err(e @ (Error::Transient { .. } | Error::Rejected(_))) => {
                self.get(&spec.name).await.map(drop).map_err(|_| e)
            }
            Err(e) => Err(e),
        }
    }

    /// Writes the keeper's files, with an end `run` from now, and has the keeper run.
    async fn keep(&self, id: &str, run: Duration, env: Option<&[(String, String)]>) -> Result<()> {
        let mut script = format!(
            "umask 077\nmkdir -p \"$HOME/.recur-box\" && cd \"$HOME/.recur-box\" || exit 1\n\
             cat > keeper.sh <<'RECUR_KEEPER'\n{KEEP}\nRECUR_KEEPER\n"
        );
        if let Some(env) = env {
            let lines: Vec<String> = env
                .iter()
                .map(|(k, v)| format!("export {k}={}", shell::quote(v)))
                .collect();
            script += &format!("cat > env <<'RECUR_ENV'\n{}\nRECUR_ENV\n", lines.join("\n"));
        }
        script += &format!(
            "echo $(($(date +%s) + {})) > until.new && mv -f until.new until && echo \"$HOME\"",
            run.as_secs()
        );
        let out = self
            .run(id, &script, false, Duration::from_secs(120))
            .await?;
        let home = done(out)?;
        let home = home.lines().last().unwrap_or_default().trim();
        if !home.starts_with('/') {
            return Err(Error::transient(
                "couldn't find the sprite's home directory",
            ));
        }
        let path = format!("/v1/sprites/{}/services/{KEEPER}", self.name(id)?);
        let running = match self.json(self.request(Method::GET, &path, &[])).await {
            Ok(s) if s["state"]["status"] == "running" => true,
            Ok(_) => false,
            Err(Error::NotFound(_)) => {
                let body =
                    json!({ "cmd": "/bin/sh", "args": [format!("{home}/.recur-box/keeper.sh")] });
                let req = self.request(Method::PUT, &path, &[("duration", "1s")]);
                return self.call(req.json(&body)).await;
            }
            Err(e) => return Err(e),
        };
        if !running {
            let start = format!("{path}/start");
            self.call(self.request(Method::POST, &start, &[("duration", "1s")]))
                .await?;
        }
        Ok(())
    }

    /// Runs a script with `sh` as the sprite's user, or root, to its end.
    async fn run(&self, id: &str, script: &str, root: bool, limit: Duration) -> Result<Output> {
        let script = shell::whole(&format!("{ENV}{script}"));
        let stdin = shell::run_stdin(script.len());
        let cmd: &[&str] = match root {
            true => &["sudo", "-n", "/bin/sh", "-c", &stdin],
            false => &["/bin/sh", "-c", &stdin],
        };
        let mut query: Vec<(&str, &str)> = cmd.iter().map(|c| ("cmd", *c)).collect();
        query.extend([("path", cmd[0]), ("stdin", "true")]);
        let path = format!("/v1/sprites/{}/exec", self.name(id)?);
        let mut ws = self.socket(&path, &query).await?;
        let mut input = vec![0u8];
        input.extend_from_slice(script.as_bytes());
        let sent = async {
            ws.send(Message::Binary(input.into())).await?;
            ws.send(Message::Binary(vec![4u8].into())).await
        };
        sent.await.map_err(Error::transient)?;
        let mut text = Vec::new();
        let read = async {
            while let Some(m) = ws.next().await {
                match m.map_err(Error::transient)? {
                    Message::Binary(b) => match b.first() {
                        Some(1 | 2) => {
                            text.extend_from_slice(&b[1..]);
                            if text.len() > 2 * MAX_TEXT {
                                text.drain(..text.len() - MAX_TEXT);
                            }
                        }
                        Some(3) => return Ok(Some(i32::from(b.get(1).copied().unwrap_or(0)))),
                        _ => {}
                    },
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(&t).unwrap_or_default();
                        if v["type"] == "exit" {
                            return Ok(v["exit_code"].as_i64().map(|c| c as i32));
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Ok(None)
        };
        let code = match tokio::time::timeout(limit + Duration::from_secs(60), read).await {
            Ok(Ok(Some(code))) => code,
            Ok(Ok(None)) => {
                return Err(Error::transient(
                    "the connection closed before the command exited",
                ));
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(Error::transient("the command timed out")),
        };
        let _ = ws.close(None).await;
        let from = text.len().saturating_sub(MAX_TEXT);
        Ok(Output {
            code,
            text: String::from_utf8_lossy(&text[from..]).into_owned(),
        })
    }

    async fn socket(&self, path: &str, query: &[(&str, &str)]) -> Result<Socket> {
        socket(&self.ws, &self.token, self.url(path, query)).await
    }

    async fn write(&self, id: &str, path: &str, mode: u32, body: Vec<u8>) -> Result<()> {
        let mode = format!("{mode:04o}");
        let query = [("path", path), ("mode", &mode), ("mkdirParents", "true")];
        let at = format!("/v1/sprites/{}/fs/write", self.name(id)?);
        let req = self
            .request(Method::PUT, &at, &query)
            .header("content-type", "application/octet-stream")
            .timeout(Duration::from_secs(1800))
            .body(body);
        self.send(req).await.map(drop)
    }

    /// The loopback port that reaches the host in `id`, made the first time.
    fn tunnel(&self, id: &str) -> Result<u16> {
        let name = self.name(id)?;
        let token = recur_base::hex(Sha256::digest(self.token.expose().as_bytes()));
        let key = format!("{}/{name}/{}", self.base, &token[..16]);
        let mut all = TUNNELS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((port, task)) = all.get(&key)
            && !task.is_finished()
        {
            return Ok(*port);
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(Error::transient)?;
        listener.set_nonblocking(true).map_err(Error::transient)?;
        let port = listener.local_addr().map_err(Error::transient)?.port();
        let listener = tokio::net::TcpListener::from_std(listener).map_err(Error::transient)?;
        let (me, path) = (self.clone(), format!("/v1/sprites/{name}/proxy"));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (me, path) = (me.clone(), path.clone());
                tokio::spawn(async move {
                    if let Err(e) = me.pipe(tcp, &path).await {
                        tracing::debug!("sprites: proxy: {e}");
                    }
                });
            }
        });
        all.insert(key, (port, task.abort_handle()));
        Ok(port)
    }

    async fn pipe(&self, mut tcp: tokio::net::TcpStream, path: &str) -> Result<()> {
        let mut ws = self.socket(path, &[]).await?;
        let hello = json!({ "host": "localhost", "port": PORT }).to_string();
        ws.send(Message::Text(hello.into()))
            .await
            .map_err(Error::transient)?;
        let answer = tokio::time::timeout(Duration::from_secs(10), ws.next()).await;
        match answer {
            Ok(Some(Ok(Message::Text(t))))
                if serde_json::from_str::<Value>(&t).unwrap_or_default()["status"]
                    == "connected" => {}
            _ => return Err(Error::transient("the port proxy couldn't connect")),
        }
        let (mut to, mut from) = ws.split();
        let (mut r, mut w) = tcp.split();
        let up = async {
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
        let down = async {
            while let Some(Ok(m)) = from.next().await {
                match m {
                    Message::Binary(b) if w.write_all(&b).await.is_err() => break,
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = w.shutdown().await;
        };
        tokio::select! {
            () = up => {}
            () = down => {}
        }
        Ok(())
    }

    fn forget(&self, id: &str) {
        let Ok(name) = self.name(id) else { return };
        let at = format!("{}/{name}/", self.base);
        let mut all = TUNNELS.lock().unwrap_or_else(|p| p.into_inner());
        all.retain(|k, (_, task)| {
            let keep = !k.starts_with(&at);
            if !keep {
                task.abort();
            }
            keep
        });
    }

    async fn paused(&self, id: &str) -> Result<()> {
        let until = Instant::now() + PAUSING;
        loop {
            match read(id, &self.get(id).await?).state {
                State::Asleep => return Ok(()),
                State::Lost => return Err(Error::Gone(format!("{id} is being deleted"))),
                _ if Instant::now() > until => {
                    return Err(Error::transient(format!(
                        "{id} won't sleep: something in it is still running"
                    )));
                }
                _ => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }
}

/// Loopback ports to sprites' hosts, by sprite and token, for as long as this process runs.
static TUNNELS: LazyLock<Mutex<HashMap<String, (u16, tokio::task::AbortHandle)>>> =
    LazyLock::new(Mutex::default);

async fn socket(client: &reqwest::Client, token: &Secret, url: url::Url) -> Result<Socket> {
    use tokio_tungstenite::tungstenite::handshake::client::generate_key;
    let res = client
        .get(url)
        .bearer_auth(token.expose())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key())
        .send()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    if res.status().as_u16() != 101 {
        return Err(refused(res).await);
    }
    let io = res
        .upgrade()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    Ok(WebSocketStream::from_raw_socket(io, Role::Client, None).await)
}

fn done(out: Output) -> Result<String> {
    match out.code {
        0 => Ok(out.text),
        _ if out.text.contains("No space left") => Err(Error::quota(out.text.trim())),
        _ => Err(Error::Rejected(out.text.trim().to_owned())),
    }
}

/// A sprite as the trait has it. A list has the same fields as a sprite.
fn read(id: &str, sprite: &Value) -> Sandbox {
    let state = match sprite["status"].as_str().unwrap_or_default() {
        "running" => State::Running,
        "warm" | "cold" | "suspended" => State::Asleep,
        "deleting" => State::Lost,
        // `error`, or what is new: what it becomes is seen next.
        _ => State::Starting,
    };
    let labels = sprite["labels"].as_array().into_iter().flatten();
    let labels = labels
        .filter_map(|l| l.as_str()?.split_once(':'))
        .filter(|(k, _)| *k != MANAGER && *k != SANDBOX);
    Sandbox {
        id: id.to_owned(),
        state,
        expires: None,
        labels: labels.map(|(k, v)| (k.to_owned(), v.to_owned())).collect(),
    }
}

/// The API's `rules`: allowed domains and everything else denied, or none for no rule at all
/// (docs: Sprite networking).
fn rules(n: &Network) -> Value {
    let deny = json!({ "domain": "*", "action": "deny" });
    let rules: Vec<Value> = match &n.access {
        Access::Open => Vec::new(),
        Access::Closed => vec![deny],
        Access::Only(d) => d
            .iter()
            .map(|d| json!({ "domain": d, "action": "allow" }))
            .chain([deny])
            .collect(),
    };
    json!({ "rules": rules })
}

/// An answer that is no success, in words that say what it means.
async fn refused(res: reqwest::Response) -> Error {
    let status = res.status().as_u16();
    let header = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok()?.trim().parse().ok());
    let problem = res
        .headers()
        .get("content-type")
        .is_some_and(|v| v.as_bytes().starts_with(b"application/problem+json"));
    let text = res.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&text).unwrap_or_default();
    let words = |k: &str| body[k].as_str().filter(|s| !s.is_empty());
    let said = words("detail")
        .or(words("message"))
        .or(body["error"]["message"].as_str())
        .or(words("error"))
        .map(str::to_owned)
        .unwrap_or_else(|| text.trim().chars().take(200).collect());
    let retry_after = body["retry_after_seconds"]
        .as_u64()
        .or(header)
        .map(Duration::from_secs);
    let message = match said.is_empty() {
        true => format!("Sprites returned HTTP {status}"),
        false => format!("{} ({status})", said.trim_end_matches('.')),
    };
    let at = words("resolve_url")
        .or(words("upgrade_url"))
        .map_or("in the Fly.io dashboard".to_owned(), |u| format!("at {u}"));
    let code = body["code"]
        .as_str()
        .or(body["error"].as_str())
        .unwrap_or_default();
    match status {
        401 | 403 if !problem => Error::Auth(format!(
            "{message}

The token is wrong, revoked, or belongs to another organization. Create a new one at sprites.dev/account."
        )),
        402 | 403 => Error::quota(format!(
            "{message}

Blocked by the Fly.io organization's plan or billing. Fix it {at}, then try again."
        )),
        404 => Error::NotFound(message),
        410 => Error::Gone(message),
        429 if code == "concurrent_sprite_limit_exceeded" => Error::quota(format!(
            "{message}

The organization is at its plan's limit of awake sprites, including ones Recur didn't start (`sprite list` shows them). Let some sleep, or raise the limit {at}."
        )),
        429 => Error::Quota {
            message,
            retry_after,
        },
        408 | 409 | 500.. => Error::Transient {
            message,
            retry_after,
        },
        _ => Error::Rejected(message),
    }
}

#[async_trait]
impl Driver for Sprites {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // A warm sprite has them; one that went cold does not, and which it is is not said.
            keeps_memory: false,
            keeps_disk: true,
            max_run: None,
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            // A request wakes the sprite, and a host only when it went no further than warm.
            wakes_on_dial: false,
            snapshots: false,
            stops_when_done: true,
        }
    }

    async fn check(&self) -> Result<Account> {
        let (ours, page) = self.pages().await?;
        let org = page["name"].as_str().unwrap_or("for this token");
        Ok(Account {
            name: format!("Sprites organization {org}"),
            arch: "amd64",
            running: ours.iter().filter(|s| s.state == State::Running).count(),
            max_running: page["running_limit"].as_u64().map(|n| n as usize),
            prices: PRICES.to_vec(),
            no_vms: false,
            prices_url: "https://fly.io/pricing/",
        })
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        if spec.source != Source::Default {
            return Err(Error::Rejected(
                "sprites run Fly.io's Ubuntu image and don't support custom images or prepared projects"
                    .into(),
            ));
        }
        match self.get(&spec.name).await {
            Ok(_) => {}
            Err(Error::NotFound(_)) => self.make(spec).await?,
            Err(e) => return Err(e),
        }
        self.set_network(&spec.name, &spec.network).await?;
        let path = format!("/v1/sprites/{}/policy/resources", self.name(&spec.name)?);
        let body = json!({ "memory": { "limit_mb": spec.size.memory_mb } });
        let req = self.request(Method::POST, &path, &[]).json(&body);
        self.call(req).await?;
        self.keep(&spec.name, spec.max_run, Some(&spec.env)).await?;
        self.describe(&spec.name).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        Ok(read(id, &self.get(id).await?))
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        Ok(self.pages().await?.0)
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        let script = format!(
            "cd \"$HOME/.recur-box\" || exit 1\nt=$(($(date +%s) + {}))\n\
             old=$(cat until 2>/dev/null || echo 0)\n[ \"$t\" -lt \"$old\" ] && t=$old\n\
             echo $t > until.new && mv -f until.new until && echo $t",
            by.as_secs()
        );
        let out = done(
            self.run(id, &script, false, Duration::from_secs(120))
                .await?,
        )?;
        let secs: u64 = out
            .lines()
            .last()
            .and_then(|l| l.trim().parse().ok())
            .ok_or_else(|| Error::transient("the sprite reported no end time"))?;
        Ok(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let name = self.name(id)?;
        if read(id, &self.get(id).await?).state == State::Asleep {
            return Ok(());
        }
        let stop = format!("/v1/sprites/{name}/services/{KEEPER}/stop");
        match self.call(self.request(Method::POST, &stop, &[])).await {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        // A keeper that died left its task, and what the host began may still run.
        let quiet = "pkill -KILL -x recur-host; curl -s -o /dev/null --max-time 10 \
                     --unix-socket /.sprite/api.sock -X DELETE http://sprite/v1/tasks/recur; \
                     echo 0 > \"$HOME/.recur-box/until\"";
        self.run(id, quiet, false, Duration::from_secs(60)).await?;
        let path = format!("/v1/sprites/{name}/exec");
        let sessions = self.json(self.request(Method::GET, &path, &[])).await?;
        for s in sessions["sessions"].as_array().into_iter().flatten() {
            if let Some(sid) = s["id"].as_str().filter(|_| s["is_active"] == true) {
                let kill = format!("{path}/{}/kill", plain(sid)?);
                match self.call(self.request(Method::POST, &kill, &[])).await {
                    // It ended meanwhile.
                    Ok(()) | Err(Error::NotFound(_) | Error::Gone(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.paused(id).await
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        if read(id, &self.get(id).await?).state == State::Lost {
            return Err(Error::Gone(format!("{id} is being deleted")));
        }
        self.keep(id, run, None).await?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let path = format!("/v1/sprites/{}", self.name(id)?);
        match self.get(id).await {
            Ok(_) => match self.call(self.request(Method::DELETE, &path, &[])).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            },
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.forget(id);
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        if read(id, &self.get(id).await?).state != State::Running {
            return Err(Error::transient(format!("{id} is not running")));
        }
        Ok(Dial {
            address: format!("ws://127.0.0.1:{}", self.tunnel(id)?),
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        let path = format!("/v1/sprites/{}/policy/network", self.name(id)?);
        let req = self.request(Method::POST, &path, &[]).json(&rules(network));
        self.call(req).await
    }

    async fn snapshot(&self, _: &str) -> Result<String> {
        Err(Error::Rejected(
            "a sprite can't start from another sprite's checkpoint".into(),
        ))
    }

    async fn delete_snapshot(&self, _: &str) -> Result<()> {
        Ok(())
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        if read(id, &self.get(id).await?).state == State::Lost {
            return Err(Error::Gone(format!("{id} is being deleted")));
        }
        self.run(id, exec.script, exec.root, exec.limit).await
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        self.get(id).await?;
        for f in files {
            self.write(id, &f.path, f.mode, f.content.clone()).await?;
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        self.get(id).await?;
        let bytes = tokio::fs::read(from).await.map_err(Error::transient)?;
        self.write(id, path, 0o600, bytes).await
    }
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

#[cfg(test)]
mod tests;
