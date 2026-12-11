//! Finds out on a person's own account what the driver takes for true and nobody could verify
//! (`docs/places.md`, Sandboxes). One small box, five minutes at most, deleted at the end.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::driver::{Size, retrying};

/// What a run costs at most, by the prices the provider documents: one vCPU and 2 GB for its
/// five minutes, two starts and a snapshot that is deleted.
pub const MOST_USD: f64 = 0.02;
/// The box a check makes on a person's account, and deletes when it ends.
pub const NAME: &str = "live-check";
const RUN: Duration = Duration::from_secs(300);

/// What was found out about one thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub what: String,
    /// As the driver assumes. `None` when it could not be looked at.
    pub as_assumed: Option<bool>,
    pub found: String,
}

type Tell<'a> = &'a (dyn Fn(Finding) + Send + Sync);

fn tell(t: Tell<'_>, what: &str, as_assumed: impl Into<Option<bool>>, found: impl Into<String>) {
    t(Finding {
        what: what.into(),
        as_assumed: as_assumed.into(),
        found: found.into(),
    });
}

/// Answers a WebSocket's handshake and says one frame, then ends with it.
const SERVER: &str = r#"
cat > /tmp/ws.js <<'EOF'
const http = require("http"), crypto = require("crypto");
const s = http.createServer((q, r) => r.end("plain"));
s.on("upgrade", (q, k) => {
  const a = crypto.createHash("sha1").update(q.headers["sec-websocket-key"] +
    "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
  k.write("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" +
    "Sec-WebSocket-Accept: " + a + "\r\n\r\n");
  k.write(Buffer.concat([Buffer.from([0x81, 5]), Buffer.from("recur")]));
});
s.listen(Number(process.argv[3]), process.argv[2]);
EOF
pkill -f /tmp/ws.js; sleep 1
setsid node /tmp/ws.js "$addr" "$port" </dev/null >/tmp/ws.log 2>&1 &
sleep 2; cat /tmp/ws.log
"#;

async fn sh(v: &Vercel, script: &str, root: bool) -> Result<Output> {
    let limit = Duration::from_secs(120);
    v.exec(
        NAME,
        Exec {
            script,
            root,
            limit,
        },
    )
    .await
}

/// Runs it. Every finding is told as it comes; the box is deleted whatever happens.
pub async fn check(v: &Vercel, t: Tell<'_>) {
    tell(
        t,
        "Cost",
        None,
        format!("Up to ${MOST_USD:.2} on your account: one sandbox with 1 vCPU for 5 minutes."),
    );
    let account = match v.check().await {
        Ok(a) => a,
        Err(e) => return tell(t, "Token, team and project work", false, e.to_string()),
    };
    tell(t, "Token, team and project work", true, account.name);
    let done = run(v, t).await;
    if let Err(e) = done {
        tell(t, "Test stopped early", false, e.to_string());
    }
    let gone = retrying(|| v.delete(NAME)).await;
    match gone {
        Ok(()) => {
            let left = v.list().await;
            let gone = left.is_ok_and(|l| l.iter().all(|s| s.id != NAME));
            let found = if gone {
                "Deleted"
            } else {
                "The test sandbox is still listed. Delete it in the Vercel dashboard."
            };
            tell(t, "Test sandbox deleted", gone, found);
        }
        Err(e) => tell(
            t,
            "Test sandbox deleted",
            false,
            format!("{e}\n\nDelete the sandbox recur-*-{NAME} in the Vercel dashboard."),
        ),
    }
}

async fn run(v: &Vercel, t: Tell<'_>) -> Result<()> {
    let spec = Spec {
        name: NAME.into(),
        source: Source::Default,
        size: Size {
            cpus: 1,
            memory_mb: 2048,
        },
        vm: false,
        max_run: RUN,
        region: None,
        network: crate::driver::Network {
            access: Access::Open,
        },
        env: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
    };
    // What a run before this one left.
    retrying(|| v.delete(NAME)).await?;
    let began = Instant::now();
    retrying(|| v.create(&spec)).await?;
    let up = until(v, State::Running).await?;
    tell(
        t,
        "A sandbox starts",
        true,
        format!("{:.1} s", began.elapsed().as_secs_f64()),
    );

    websockets(v, t).await;
    taken(v, t, &spec).await;
    listed(v, t).await;
    inside(v, t).await;
    large(v, t).await;
    extending(v, t, up.expires).await;
    sleeping(v, t).await
}

async fn until(v: &Vercel, want: State) -> Result<Sandbox> {
    let end = Instant::now() + STOPPING;
    loop {
        let s = v.describe(NAME).await?;
        if s.state == want {
            return Ok(s);
        }
        if s.state == State::Lost || Instant::now() > end {
            return Err(Error::transient(format!("the sandbox is {:?}", s.state)));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn websockets(v: &Vercel, t: Tell<'_>) {
    const WHAT: &str = "Recur can connect to it";
    let serve = async |addr: &str| {
        let script = format!("addr={addr}\nport={PORT}\n{SERVER}");
        sh(v, &script, false).await
    };
    let dialed = async {
        let d = v.connect(NAME).await?;
        dial(&d.address).await
    };
    match serve("0.0.0.0").await {
        Ok(o) if o.text.trim().is_empty() => {}
        Ok(o) => {
            return tell(
                t,
                WHAT,
                None,
                format!("Test server didn't start: {}", o.text),
            );
        }
        Err(e) => return tell(t, WHAT, None, e.to_string()),
    }
    match dialed.await {
        Ok(()) => tell(t, WHAT, true, "Connected and received a frame"),
        Err(e) => tell(
            t,
            WHAT,
            false,
            format!("{e}\n\nRecur can't reach a sandbox without this, so nothing else will work."),
        ),
    }
    if serve("127.0.0.1").await.is_ok() {
        let reached = async {
            let d = v.connect(NAME).await?;
            dial(&d.address).await
        };
        let needed = reached.await.is_err();
        let found = match needed {
            true => "A server on 127.0.0.1 is not reachable",
            false => "A server on 127.0.0.1 is reachable too",
        };
        tell(t, "Servers must listen on 0.0.0.0", needed, found);
    }
}

/// Opens a WebSocket and reads the server's frame.
async fn dial(address: &str) -> std::result::Result<(), Error> {
    let url = address.replacen("ws", "http", 1);
    let client = recur_http::client(|b| {
        b.http1_only()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
    });
    let res = client
        .get(format!("{url}/ws"))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    if res.status().as_u16() != 101 {
        return Err(Error::Rejected(format!("got HTTP {}", res.status())));
    }
    let mut ws = res
        .upgrade()
        .await
        .map_err(|e| Error::transient(e.without_url()))?;
    let mut frame = [0; 7];
    let read = ws.read_exact(&mut frame);
    match tokio::time::timeout(Duration::from_secs(10), read).await {
        Ok(Ok(_)) if frame.ends_with(b"recur") => {
            let _ = ws.shutdown().await;
            Ok(())
        }
        _ => Err(Error::transient("no frame received")),
    }
}

async fn taken(v: &Vercel, t: Tell<'_>, spec: &Spec) {
    const WHAT: &str = "Duplicate names are refused";
    let Ok(body) = v.body(spec) else { return };
    let req = v.request(Method::POST, "/v4/sandboxes", &[]).json(&body);
    match req.send().await {
        Ok(r) => {
            let code = r.status().as_u16();
            tell(t, WHAT, code == 409, format!("Got HTTP {code}"));
        }
        Err(e) => tell(t, WHAT, None, e.without_url().to_string()),
    }
}

async fn listed(v: &Vercel, t: Tell<'_>) {
    const WHAT: &str = "Recur finds its own sandboxes";
    let tag = format!("{MANAGER}:recur-nobody");
    let query = [("project", &*v.project), ("limit", "50"), ("tags", &*tag)];
    let none = v
        .json(v.request(Method::GET, "/v2/sandboxes", &query))
        .await;
    match (v.list().await, none) {
        (Ok(l), Ok(none)) => {
            let empty = none["sandboxes"].as_array().is_some_and(Vec::is_empty);
            let has = l.iter().any(|s| s.id == NAME);
            let found = match (has, empty) {
                (true, true) => "Yes",
                (false, _) => "The test sandbox is missing from the list",
                (_, false) => "Sandboxes Recur didn't create are listed too",
            };
            tell(t, WHAT, has && empty, found);
        }
        (Err(e), _) | (_, Err(e)) => tell(t, WHAT, false, e.to_string()),
    }
}

async fn inside(v: &Vercel, t: Tell<'_>) {
    let one = async |what: &str, script: &str, root: bool, ok: fn(&str) -> bool| match sh(
        v, script, root,
    )
    .await
    {
        Ok(o) => tell(t, what, o.code == 0 && ok(o.text.trim()), o.text.trim()),
        Err(e) => tell(t, what, None, e.to_string()),
    };
    let any: fn(&str) -> bool = |s| !s.is_empty();
    one(
        "Commands run as your user",
        "id -un; echo $HOME",
        false,
        any,
    )
    .await;
    one("Commands run as root", "id -un; echo $HOME", true, any).await;
    let file = File {
        path: "recur-live".into(),
        content: b"x".to_vec(),
        mode: 0o600,
    };
    match v.put(NAME, &[file]).await {
        Ok(()) => {
            let own =
                "[ \"$(stat -c %U recur-live)\" = \"$(id -un)\" ] && stat -c '%U %a' recur-live";
            one("Files can be copied in", own, false, |s| s.ends_with("600")).await;
        }
        Err(e) => tell(t, "Files can be copied in", false, e.to_string()),
    }
    let apt = "apt-get update -qq >/dev/null 2>&1 && apt-cache policy libjavascriptcoregtk-6.0-1 | sed -n 3p";
    one("Packages can be installed", apt, true, any).await;
    one(
        "Required tools are installed",
        "command -v git && command -v setsid",
        false,
        any,
    )
    .await;
}

async fn large(v: &Vercel, t: Tell<'_>) {
    const WHAT: &str = "Large files can be copied in";
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => return tell(t, WHAT, None, e.to_string()),
    };
    let path = dir.path().join("large");
    // Nothing that packs well: what counts is the size of the request.
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let bytes: Vec<u8> = (0..30 << 17)
        .flat_map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        })
        .collect();
    if let Err(e) = std::fs::write(&path, bytes) {
        return tell(t, WHAT, None, e.to_string());
    }
    match v.upload(NAME, &path, "recur-large").await {
        Ok(()) => tell(t, WHAT, true, "Yes"),
        Err(e) => tell(t, WHAT, false, e.to_string()),
    }
}

async fn extending(v: &Vercel, t: Tell<'_>, before: Option<SystemTime>) {
    const WHAT: &str = "Run time can be extended";
    match v.extend(NAME, RUN + Duration::from_secs(20)).await {
        Ok(said) => {
            let now = v.describe(NAME).await.ok().and_then(|s| s.expires);
            let near = |a: SystemTime, b: SystemTime| {
                let d = a.duration_since(b).or_else(|_| b.duration_since(a));
                d.is_ok_and(|d| d < Duration::from_secs(5))
            };
            let ok = now.is_some_and(|n| near(n, said)) && now > before;
            let found = match (now, ok) {
                (_, true) => "Yes".to_owned(),
                (None, _) => "The sandbox reports no end time".to_owned(),
                (Some(_), false) => "The end time didn't change".to_owned(),
            };
            tell(t, WHAT, ok, found);
        }
        Err(e) => tell(t, WHAT, false, e.to_string()),
    }
    const PAST: &str = "The plan's run time limit is reported";
    match v.extend(NAME, Duration::from_secs(40 * 24 * 3600)).await {
        Err(Error::Quota { message, .. }) => tell(t, PAST, true, message),
        Err(e) => tell(t, PAST, false, e.to_string()),
        Ok(_) => tell(t, PAST, false, "Allowed, expected a limit error"),
    }
}

async fn sleeping(v: &Vercel, t: Tell<'_>) -> Result<()> {
    let began = Instant::now();
    retrying(|| v.sleep(NAME)).await?;
    let got = v.get(NAME, false).await?;
    tell(
        t,
        "Stopping saves a snapshot",
        got["sandbox"]["currentSnapshotId"].is_string(),
        format!("{:.1} s", began.elapsed().as_secs_f64()),
    );
    let name = v.name(NAME)?;
    let query = [("project", &*v.project), ("name", &*name), ("limit", "50")];
    let all = v
        .json(v.request(Method::GET, "/v2/sandboxes/snapshots", &query))
        .await;
    match all {
        Ok(all) => {
            let how: Vec<&str> = all["snapshots"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["creationMethod"].as_str())
                .collect();
            let ok = !how.is_empty() && how.iter().all(|h| *h == "automatic");
            tell(t, "Stop snapshots are marked automatic", ok, how.join(", "));
        }
        Err(e) => tell(
            t,
            "Stop snapshots are marked automatic",
            false,
            e.to_string(),
        ),
    }
    let began = Instant::now();
    retrying(|| v.wake(NAME, RUN)).await?;
    until(v, State::Running).await?;
    let kept = sh(v, "cat recur-live", false).await?;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "It wakes with its files", kept.text.trim() == "x", found);
    let path = v.session(NAME).await?.replacen("/v2/", "/v3/", 1);
    let req = v.request(Method::POST, &format!("{path}/snapshot"), &[]);
    let req = req.json(&json!({ "expiration": 0 })).timeout(STOPPING);
    let taken = v.json(req).await;
    match taken {
        Ok(got) => {
            let id = got["snapshot"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let query = [("project", &*v.project), ("name", &*name), ("limit", "50")];
            let all = v
                .json(v.request(Method::GET, "/v2/sandboxes/snapshots", &query))
                .await;
            let how = all.ok().and_then(|all| {
                let list = all["snapshots"].as_array()?.clone();
                let one = list.into_iter().find(|s| s["id"] == *id)?;
                one["creationMethod"].as_str().map(str::to_owned)
            });
            let found = how.clone().unwrap_or_else(|| "not in the list".into());
            tell(
                t,
                "Requested snapshots are not marked automatic",
                how.is_some_and(|h| h != "automatic"),
                found,
            );
            v.delete_snapshot(&id).await?;
            let again = v.delete_snapshot(&id).await;
            tell(
                t,
                "Deleting a snapshot twice is fine",
                again.is_ok(),
                match again {
                    Ok(()) => "Yes".to_owned(),
                    Err(e) => e.to_string(),
                },
            );
        }
        Err(e) => tell(t, "Taking a snapshot", false, e.to_string()),
    }
    Ok(())
}
