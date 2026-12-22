//! Finds out on a person's own account what the driver takes for true and nobody could verify
//! (`docs/places.md`, Sandboxes). One sandbox of two vCPUs and 2 GB, five minutes at most, deleted
//! at the end. The first run builds Recur's template of that size, which stays on the account.

use super::*;
use crate::driver::retrying;
use crate::sprites::live::dial;
pub use crate::vercel::live::Finding;

/// What a run costs at most, by the prices E2B publishes: two vCPUs and 2 GiB for five minutes.
/// E2B lists no price for building a template.
pub const MOST_USD: f64 = 0.02;
use crate::vercel::live::NAME;
const RUN: Duration = Duration::from_secs(300);
const SIZE: Size = Size {
    cpus: 2,
    memory_mb: 2048,
};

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
  k.write(Buffer.concat([Buffer.from([0x82, 5]), Buffer.from("recur")]));
});
s.listen(Number(process.argv[3]), process.argv[2]);
EOF
pkill -f /tmp/ws.js; sleep 1
setsid node /tmp/ws.js "$addr" "$port" </dev/null >/tmp/ws.log 2>&1 &
sleep 2; cat /tmp/ws.log
"#;

async fn sh(e: &E2b, script: &str, root: bool) -> Result<Output> {
    let limit = Duration::from_secs(120);
    e.exec(
        NAME,
        Exec {
            script,
            root,
            limit,
        },
    )
    .await
}

/// Runs it. Every finding is told as it comes; the sandbox is deleted whatever happens.
pub async fn check(e: &E2b, t: Tell<'_>) {
    tell(
        t,
        "Cost",
        None,
        format!(
            "Up to ${MOST_USD:.2} on your account: one sandbox with 2 vCPUs and 2 GB for 5 minutes. The first run also builds Recur's template at that size, which takes a few minutes and stays on your account."
        ),
    );
    let account = match e.check().await {
        Ok(a) => a,
        Err(err) => return tell(t, "API key works", false, err.to_string()),
    };
    tell(t, "API key works", true, account.name);
    if let Err(err) = run(e, t).await {
        tell(t, "Test stopped early", false, err.to_string());
    }
    match retrying(|| e.delete(NAME)).await {
        Ok(()) => {
            let gone = matches!(e.describe(NAME).await, Err(Error::NotFound(_)));
            let found = match gone {
                true => "Deleted",
                false => "The test sandbox is still listed. Kill it in the E2B dashboard.",
            };
            tell(t, "Test sandbox deleted", gone, found);
        }
        Err(err) => tell(
            t,
            "Test sandbox deleted",
            false,
            format!(
                "{err}\n\nKill the sandbox with metadata recur-sandbox={NAME} in the E2B dashboard."
            ),
        ),
    }
}

async fn run(e: &E2b, t: Tell<'_>) -> Result<()> {
    retrying(|| e.delete(NAME)).await?;
    let began = Instant::now();
    let template = e.template(SIZE).await?;
    let found = format!("{template}, {:.0} s", began.elapsed().as_secs_f64());
    tell(t, "Recur's image builds", true, found);
    let spec = Spec {
        name: NAME.into(),
        source: Source::Image(template),
        size: SIZE,
        vm: true,
        max_run: RUN,
        region: None,
        network: Network {
            access: Access::Open,
        },
        env: vec![("RECUR_LIVE".into(), "1".into())],
        files: Vec::new(),
        labels: Vec::new(),
    };
    let began = Instant::now();
    retrying(|| e.create(&spec)).await?;
    let up = e.describe(NAME).await?.state == State::Running;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "A sandbox starts", up, found);

    inside(e, t).await;
    port(e, t).await;
    listed(e, t).await;
    large(e, t).await;
    network(e, t).await;
    memory(e, t).await
}

async fn inside(e: &E2b, t: Tell<'_>) {
    let one = async |what: &str, script: &str, root: bool, ok: fn(&str) -> bool| match sh(
        e, script, root,
    )
    .await
    {
        Ok(o) => tell(t, what, o.code == 0 && ok(o.text.trim()), o.text.trim()),
        Err(err) => tell(t, what, None, err.to_string()),
    };
    one(
        "Commands run as your user",
        "id -un; echo $HOME",
        false,
        |x| x.starts_with("user\n/home/user"),
    )
    .await;
    one("Commands run as root", "id -un; echo $HOME", true, |x| {
        x.starts_with("root")
    })
    .await;
    one("The CPU is x86_64", "uname -m", false, |x| x == "x86_64").await;
    let file = File {
        path: "recur-live".into(),
        content: b"x".to_vec(),
        mode: 0o600,
    };
    match e.put(NAME, &[file]).await {
        Ok(()) => {
            let own =
                "[ \"$(stat -c %U recur-live)\" = \"$(id -un)\" ] && stat -c '%U %a' recur-live";
            one("Files can be copied in", own, false, |x| x.ends_with("600")).await;
        }
        Err(err) => tell(t, "Files can be copied in", false, err.to_string()),
    }
    let has = "command -v git && command -v curl && command -v setsid && command -v claude \
               && ls /usr/lib/*/libjavascriptcoregtk-6.0.so.1";
    one("Required tools are installed", has, false, |x| {
        !x.is_empty()
    })
    .await;
}

async fn port(e: &E2b, t: Tell<'_>) {
    const WHAT: &str = "Recur can connect to it";
    let script = format!("addr=0.0.0.0\nport={PORT}\n{SERVER}");
    match sh(e, &script, false).await {
        Ok(o) if o.text.trim().is_empty() => {}
        Ok(o) => {
            return tell(
                t,
                WHAT,
                None,
                format!("Test server didn't start: {}", o.text),
            );
        }
        Err(err) => return tell(t, WHAT, None, err.to_string()),
    }
    let dialed = async {
        let d = e.connect(NAME).await?;
        dial(&d.address).await
    };
    match dialed.await {
        Ok(()) => tell(t, WHAT, true, "Connected and received a frame"),
        Err(err) => tell(
            t,
            WHAT,
            false,
            format!(
                "{err}\n\nRecur can't reach a sandbox without this, so nothing else will work."
            ),
        ),
    }
    const CLOSED: &str = "Ports are private";
    let bare = async {
        let (sid, d) = e.running(NAME).await?;
        let url = e.port_url(&sid, &d, PORT);
        let res =
            e.ws.get(format!("{url}/"))
                .header("e2b-sandbox-id", &sid)
                .header("e2b-sandbox-port", PORT.to_string())
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|err| Error::transient(err.without_url()))?;
        Ok::<_, Error>(res.status().as_u16())
    };
    match bare.await {
        Ok(code) => tell(
            t,
            CLOSED,
            (400..500).contains(&code),
            format!("Got HTTP {code}"),
        ),
        Err(err) => tell(t, CLOSED, None, err.to_string()),
    }
    const LIVES: &str = "Background processes keep running";
    match sh(e, "sleep 3; pgrep -f /tmp/ws.js", false).await {
        Ok(o) => tell(t, LIVES, o.code == 0, o.text.trim()),
        Err(err) => tell(t, LIVES, None, err.to_string()),
    }
}

async fn listed(e: &E2b, t: Tell<'_>) {
    const WHAT: &str = "Recur finds its own sandboxes";
    let nobody = E2b {
        manager: "recur-nobody".into(),
        ..e.clone()
    };
    match (e.list().await, nobody.list().await) {
        (Ok(l), Ok(none)) => {
            let has = l.iter().any(|x| x.id == NAME);
            let found = match (has, none.is_empty()) {
                (true, true) => "Yes",
                (false, _) => "The test sandbox is missing from the list",
                (_, false) => "Sandboxes Recur didn't create are listed too",
            };
            tell(t, WHAT, has && none.is_empty(), found);
        }
        (Err(err), _) | (_, Err(err)) => tell(t, WHAT, false, err.to_string()),
    }
}

async fn large(e: &E2b, t: Tell<'_>) {
    const WHAT: &str = "Large files can be copied in";
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => return tell(t, WHAT, None, err.to_string()),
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
    if let Err(err) = std::fs::write(&path, bytes) {
        return tell(t, WHAT, None, err.to_string());
    }
    match e.upload(NAME, &path, "recur-large").await {
        Ok(()) => tell(t, WHAT, true, "Yes"),
        Err(err) => tell(t, WHAT, false, err.to_string()),
    }
}

/// A domain by HTTPS: whether it answered, and what.
async fn get(e: &E2b, url: &str) -> Result<Output> {
    sh(e, &format!("curl -sS -m 20 {}", shell::quote(url)), false).await
}

async fn network(e: &E2b, t: Tell<'_>) {
    const WHAT: &str = "The network allowlist works";
    if let Err(err) = e.set_network(NAME, &Network::only(&["github.com"])).await {
        return tell(t, WHAT, false, err.to_string());
    }
    match (
        get(e, "https://github.com/").await,
        get(e, "https://example.com/").await,
    ) {
        (Ok(a), Ok(r)) => {
            let found = format!("github.com: {}; example.com: {}", a.code, r.code);
            tell(t, WHAT, a.code == 0 && r.code != 0, found);
        }
        (Err(err), _) | (_, Err(err)) => tell(t, WHAT, None, err.to_string()),
    }
}

async fn memory(e: &E2b, t: Tell<'_>) -> Result<()> {
    sh(e, "setsid sleep 600 </dev/null >/dev/null 2>&1 &", false).await?;
    let began = Instant::now();
    retrying(|| e.sleep(NAME)).await?;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "It pauses", true, found);
    let began = Instant::now();
    retrying(|| e.wake(NAME, RUN)).await?;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    let kept = sh(e, "cat recur-live", false).await?;
    tell(
        t,
        "It resumes with its files",
        kept.text.trim() == "x",
        found,
    );
    let runs = sh(e, "pgrep -x sleep", false).await?;
    tell(
        t,
        "It resumes with its processes running",
        runs.code == 0,
        runs.text.trim(),
    );
    let end = SystemTime::now() + RUN + Duration::from_secs(20);
    match e.extend(NAME, RUN + Duration::from_secs(20)).await {
        Ok(said) => {
            let near = said
                .duration_since(end)
                .or_else(|_| end.duration_since(said))
                .is_ok_and(|d| d < Duration::from_secs(10));
            tell(t, "Run time can be extended", near, "Yes");
        }
        Err(err) => tell(t, "Run time can be extended", false, err.to_string()),
    }
    Ok(())
}
