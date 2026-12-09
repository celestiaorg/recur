//! Finds out on a person's own account what the driver takes for true and nobody could verify
//! (`docs/places.md`, Sandboxes). One sprite, five minutes at most, deleted at the end.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::driver::retrying;
pub use crate::vercel::live::Finding;

/// What a run costs at most, by the prices the provider documents: all eight vCPUs and 2 GB busy
/// for its five minutes, and a disk of a few hundred MB.
pub const MOST_USD: f64 = 0.03;
use crate::vercel::live::NAME;
const RUN: Duration = Duration::from_secs(300);
/// Twice as long as a sprite with nothing at work stays awake.
const IDLE: Duration = match cfg!(test) {
    true => Duration::from_millis(10),
    false => Duration::from_secs(60),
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

async fn sh(s: &Sprites, script: &str, root: bool) -> Result<Output> {
    let limit = Duration::from_secs(120);
    s.exec(
        NAME,
        Exec {
            script,
            root,
            limit,
        },
    )
    .await
}

/// Runs it. Every finding is told as it comes; the sprite is deleted whatever happens.
pub async fn check(s: &Sprites, t: Tell<'_>) {
    tell(
        t,
        "Cost",
        None,
        format!("Up to ${MOST_USD:.2} on your account: one sprite for 5 minutes."),
    );
    let account = match s.check().await {
        Ok(a) => a,
        Err(e) => return tell(t, "Token works", false, e.to_string()),
    };
    tell(t, "Token works", true, account.name);
    if let Err(e) = run(s, t).await {
        tell(t, "Test stopped early", false, e.to_string());
    }
    match retrying(|| s.delete(NAME)).await {
        Ok(()) => {
            let left = s.list().await;
            let gone = left.is_ok_and(|l| l.iter().all(|x| x.id != NAME));
            let found = match gone {
                true => "Deleted",
                false => "The test sprite is still listed. Delete it in the Sprites dashboard.",
            };
            tell(t, "Test sandbox deleted", gone, found);
        }
        Err(e) => tell(
            t,
            "Test sandbox deleted",
            false,
            format!("{e}\n\nDelete the sprite recur-*-{NAME} in the Sprites dashboard."),
        ),
    }
}

async fn run(s: &Sprites, t: Tell<'_>) -> Result<()> {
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
        network: Network {
            access: Access::Open,
        },
        env: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
    };
    retrying(|| s.delete(NAME)).await?;
    let began = Instant::now();
    retrying(|| s.create(&spec)).await?;
    let up = s.describe(NAME).await?.state == State::Running;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "A sprite starts", up, found);

    inside(s, t).await;
    proxied(s, t).await;
    listed(s, t).await;
    large(s, t).await;
    held(s, t).await;
    network(s, t).await;
    sleeping(s, t).await
}

async fn inside(s: &Sprites, t: Tell<'_>) {
    let one = async |what: &str, script: &str, root: bool, ok: fn(&str) -> bool| match sh(
        s, script, root,
    )
    .await
    {
        Ok(o) => tell(t, what, o.code == 0 && ok(o.text.trim()), o.text.trim()),
        Err(e) => tell(t, what, None, e.to_string()),
    };
    let any: fn(&str) -> bool = |x| !x.is_empty();
    one(
        "Commands run as your user",
        "id -un; echo $HOME",
        false,
        any,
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
    match s.put(NAME, &[file]).await {
        Ok(()) => {
            let own =
                "[ \"$(stat -c %U recur-live)\" = \"$(id -un)\" ] && stat -c '%U %a' recur-live";
            one("Files can be copied in", own, false, |x| x.ends_with("600")).await;
        }
        Err(e) => tell(t, "Files can be copied in", false, e.to_string()),
    }
    let apt = "apt-get update -qq >/dev/null 2>&1 && apt-cache policy libjavascriptcoregtk-6.0-1 | sed -n 3p";
    one("Packages can be installed", apt, true, any).await;
    one(
        "Required tools are installed",
        "command -v git && command -v curl && command -v setsid",
        false,
        any,
    )
    .await;
}

async fn proxied(s: &Sprites, t: Tell<'_>) {
    const WHAT: &str = "Recur can connect to it";
    let script = format!("addr=0.0.0.0\nport={PORT}\n{SERVER}");
    match sh(s, &script, false).await {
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
    let dialed = async {
        let d = s.connect(NAME).await?;
        dial(&d.address).await
    };
    match dialed.await {
        Ok(()) => tell(t, WHAT, true, "Connected and received a frame"),
        Err(e) => tell(
            t,
            WHAT,
            false,
            format!("{e}\n\nRecur can't reach a sprite without this, so nothing else will work."),
        ),
    }
    const LIVES: &str = "Background processes keep running";
    match sh(s, "sleep 3; pgrep -f /tmp/ws.js", false).await {
        Ok(o) => tell(t, LIVES, o.code == 0, o.text.trim()),
        Err(e) => tell(t, LIVES, None, e.to_string()),
    }
}

/// Opens a WebSocket and reads the server's frame.
pub(crate) async fn dial(address: &str) -> std::result::Result<(), Error> {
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

async fn listed(s: &Sprites, t: Tell<'_>) {
    const WHAT: &str = "Recur finds its own sprites";
    let nobody = Sprites {
        manager: "recur-nobody".into(),
        ..s.clone()
    };
    match (s.list().await, nobody.list().await) {
        (Ok(l), Ok(none)) => {
            let has = l.iter().any(|x| x.id == NAME);
            let found = match (has, none.is_empty()) {
                (true, true) => "Yes",
                (false, _) => "The test sprite is missing from the list",
                (_, false) => "Sprites Recur didn't create are listed too",
            };
            tell(t, WHAT, has && none.is_empty(), found);
        }
        (Err(e), _) | (_, Err(e)) => tell(t, WHAT, false, e.to_string()),
    }
}

async fn large(s: &Sprites, t: Tell<'_>) {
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
    match s.upload(NAME, &path, "recur-large").await {
        Ok(()) => tell(t, WHAT, true, "Yes"),
        Err(e) => tell(t, WHAT, false, e.to_string()),
    }
}

async fn held(s: &Sprites, t: Tell<'_>) {
    const WHAT: &str = "It stays awake while in use";
    tokio::time::sleep(IDLE).await;
    match s.describe(NAME).await {
        Ok(d) => tell(t, WHAT, d.state == State::Running, format!("{:?}", d.state)),
        Err(e) => tell(t, WHAT, None, e.to_string()),
    }
}

async fn network(s: &Sprites, t: Tell<'_>) {
    const WHAT: &str = "The network allowlist works";
    let only = Network {
        access: Access::Only(vec!["github.com".into()]),
    };
    if let Err(e) = s.set_network(NAME, &only).await {
        return tell(t, WHAT, false, e.to_string());
    }
    let allowed = sh(s, "getent hosts github.com", false).await;
    let refused = sh(s, "getent hosts example.com", false).await;
    match (allowed, refused) {
        (Ok(a), Ok(r)) => {
            let ok = a.code == 0 && r.code != 0;
            let found = format!("github.com: {}; example.com: {}", a.code, r.code);
            tell(t, WHAT, ok, found);
        }
        (Err(e), _) | (_, Err(e)) => tell(t, WHAT, None, e.to_string()),
    }
}

async fn sleeping(s: &Sprites, t: Tell<'_>) -> Result<()> {
    let began = Instant::now();
    retrying(|| s.sleep(NAME)).await?;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "It sleeps when idle", true, found);
    let began = Instant::now();
    retrying(|| s.wake(NAME, RUN)).await?;
    let kept = sh(s, "cat recur-live", false).await?;
    let found = format!("{:.1} s", began.elapsed().as_secs_f64());
    tell(t, "It wakes with its files", kept.text.trim() == "x", found);
    let end = SystemTime::now() + RUN + Duration::from_secs(20);
    match s.extend(NAME, RUN + Duration::from_secs(20)).await {
        Ok(said) => {
            let near = said
                .duration_since(end)
                .or_else(|_| end.duration_since(said))
                .is_ok_and(|d| d < Duration::from_secs(10));
            tell(t, "Run time can be extended", near, "Yes");
        }
        Err(e) => tell(t, "Run time can be extended", false, e.to_string()),
    }
    Ok(())
}
