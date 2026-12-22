//! The Apple container driver for real: on this Mac, or on the Mac that `RECUR_TEST_APPLE_SSH`
//! names (`[user@]host`, reached by the system `ssh` without a password). Everything is made for a
//! Manager of the test's own, whose name all of it carries, and is deleted at the end.
//!
//! With `container` installed and its service started there, and `RECUR_TEST_LINUX` as `rig.rs`
//! says (only `v1` is used):
//!
//! `cargo nextest run -p recur-runners --run-ignored only --no-capture -E 'test(apple::)'`

use std::collections::HashMap;
use std::io::Read as _;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use recur_runners::Artifact;
use recur_runners::apple::Apple;
use recur_runners::driver::{
    Account, Capabilities, DEFAULT_DOMAINS, Dial, Driver, Error, Exec, File, Network, Output,
    Sandbox, Size, Source, Spec, State,
};
use recur_runners::provision::{self, Identity};
use serde_json::Value;

use crate::rig::{Desk, linux, run};

fn ssh() -> Option<String> {
    std::env::var("RECUR_TEST_APPLE_SSH")
        .ok()
        .filter(|s| !s.is_empty())
}

/// `container <args>` where the driver runs it, and its standard output.
fn container(args: &[&str]) -> String {
    const PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    let out = match ssh() {
        Some(host) => {
            let words: Vec<String> = args.iter().map(|a| format!("'{a}'")).collect();
            let line = format!("PATH={PATH} container {}", words.join(" "));
            run(Command::new("ssh").args(["-o", "BatchMode=yes", &host, &line]))
        }
        None => run(Command::new("container").args(args).env("PATH", PATH)),
    };
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn json(args: &[&str]) -> Vec<Value> {
    serde_json::from_str(&container(args)).unwrap_or_default()
}

/// Deletes what the test made, also when it failed.
struct Manager(String);

impl Manager {
    fn new(what: &str) -> Self {
        let m = Self(format!("t{:08}{what}", std::process::id()));
        m.clean();
        m
    }

    fn short(&self) -> &str {
        &self.0[..12.min(self.0.len())]
    }

    fn mine(&self, v: &Value) -> bool {
        v["configuration"]["labels"]["build.recur.manager"] == *self.0
    }

    /// What of `kind` (containers, volumes, networks) is still this Manager's.
    fn left(&self, kind: &str) -> Vec<String> {
        let args: &[&str] = match kind {
            "container" => &["list", "--all", "--format", "json"],
            kind => &[kind, "list", "--format", "json"],
        };
        let all = json(args);
        let ids = all.iter().filter(|v| self.mine(v));
        ids.filter_map(|v| Some(v["id"].as_str()?.to_owned()))
            .collect()
    }

    fn clean(&self) {
        for id in self.left("container") {
            container(&["delete", "--force", &id]);
        }
        for kind in ["volume", "network"] {
            for id in self.left(kind) {
                container(&[kind, "delete", &id]);
            }
        }
        let repository = format!("recur-box-{}:", self.short());
        for i in json(&["image", "list", "--format", "json"]) {
            let name = i["configuration"]["name"].as_str().unwrap_or_default();
            let name = name.strip_prefix("docker.io/library/").unwrap_or(name);
            if name.starts_with(&repository) {
                container(&["image", "delete", name]);
            }
        }
    }
}

impl Drop for Manager {
    /// `RECUR_TEST_KEEP` keeps what a failed test made, to look at; the next run removes it.
    fn drop(&mut self) {
        if !(std::thread::panicking() && std::env::var_os("RECUR_TEST_KEEP").is_some()) {
            self.clean();
        }
    }
}

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 2,
            memory_mb: 2048,
        },
        vm: false,
        max_run: Duration::from_secs(900),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("GREETING".into(), "it's $(id) \"x\"".into())],
        files: vec![File {
            path: "a dir/fi le".into(),
            content: b"placed".to_vec(),
            mode: 0o640,
        }],
        labels: vec![("workspace".into(), "w1".into())],
    }
}

fn quiet() -> &'static (dyn Fn(&str) + Send + Sync) {
    &|s| println!("  {s}")
}

fn took(what: &str, from: Instant) {
    println!("TIME {what}: {:.1} s", from.elapsed().as_secs_f64());
}

/// The driver, and with `RECUR_TEST_APPLE_RELAY` a relay of this process's own to each gate in
/// place of Apple's helper, while that may not reach containers (Privacy & Security > Local
/// Network): only the published port is then not what is tested.
struct Mac {
    apple: Apple,
    relays: tokio::sync::Mutex<HashMap<(String, String), u16>>,
    short: String,
}

fn relaying() -> bool {
    std::env::var_os("RECUR_TEST_APPLE_RELAY").is_some()
}

impl Mac {
    async fn relay(&self, id: &str) -> recur_runners::driver::Result<Dial> {
        let gate = format!("recur-gate-{}-{id}", self.short);
        let (ip, _) = address(&gate, &format!("recur-out-{}", self.short));
        let mut relays = self.relays.lock().await;
        let key = (id.to_owned(), ip.clone());
        if !relays.contains_key(&key) {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            relays.insert(key.clone(), l.local_addr().unwrap().port());
            tokio::spawn(async move {
                while let Ok((mut c, _)) = l.accept().await {
                    let to = format!("{ip}:7000");
                    tokio::spawn(async move {
                        if let Ok(mut g) = tokio::net::TcpStream::connect(to).await {
                            let _ = tokio::io::copy_bidirectional(&mut c, &mut g).await;
                        }
                    });
                }
            });
        }
        Ok(Dial {
            address: format!("ws://127.0.0.1:{}", relays[&key]),
            headers: Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl Driver for Mac {
    fn capabilities(&self) -> Capabilities {
        self.apple.capabilities()
    }
    async fn check(&self) -> recur_runners::driver::Result<Account> {
        self.apple.check().await
    }
    async fn source(&self, a: &Artifact) -> recur_runners::driver::Result<Source> {
        self.apple.source(a).await
    }
    async fn create(&self, spec: &Spec) -> recur_runners::driver::Result<Sandbox> {
        self.apple.create(spec).await
    }
    async fn describe(&self, id: &str) -> recur_runners::driver::Result<Sandbox> {
        self.apple.describe(id).await
    }
    async fn list(&self) -> recur_runners::driver::Result<Vec<Sandbox>> {
        self.apple.list().await
    }
    async fn extend(&self, id: &str, by: Duration) -> recur_runners::driver::Result<SystemTime> {
        self.apple.extend(id, by).await
    }
    async fn sleep(&self, id: &str) -> recur_runners::driver::Result<()> {
        self.apple.sleep(id).await
    }
    async fn wake(&self, id: &str, run: Duration) -> recur_runners::driver::Result<Sandbox> {
        self.apple.wake(id, run).await
    }
    async fn delete(&self, id: &str) -> recur_runners::driver::Result<()> {
        self.apple.delete(id).await
    }
    async fn connect(&self, id: &str) -> recur_runners::driver::Result<Dial> {
        let dial = self.apple.connect(id).await?;
        match relaying() {
            true => self.relay(id).await,
            false => Ok(dial),
        }
    }
    async fn set_network(&self, id: &str, n: &Network) -> recur_runners::driver::Result<()> {
        self.apple.set_network(id, n).await
    }
    async fn snapshot(&self, id: &str) -> recur_runners::driver::Result<String> {
        self.apple.snapshot(id).await
    }
    async fn delete_snapshot(&self, s: &str) -> recur_runners::driver::Result<()> {
        self.apple.delete_snapshot(s).await
    }
    async fn exec(&self, id: &str, e: Exec<'_>) -> recur_runners::driver::Result<Output> {
        self.apple.exec(id, e).await
    }
    async fn put(&self, id: &str, f: &[File]) -> recur_runners::driver::Result<()> {
        self.apple.put(id, f).await
    }
    async fn upload(&self, id: &str, from: &Path, to: &str) -> recur_runners::driver::Result<()> {
        self.apple.upload(id, from, to).await
    }
}

async fn sh(d: &Mac, id: &str, script: &str) -> String {
    let exec = Exec {
        script,
        root: false,
        limit: Duration::from_secs(60),
    };
    d.exec(id, exec).await.unwrap().text.trim().to_owned()
}

async fn driver(m: &Manager, a: &Artifact) -> Mac {
    let mut d = Apple::new(ssh().as_deref(), &m.0).unwrap();
    let t = Instant::now();
    d.build(a).await.unwrap();
    took("the image (built, or there already)", t);
    // After the image, so that it also tries a published port.
    match d.check().await {
        Err(Error::Rejected(m)) if relaying() && m.contains("Local Network") => {
            println!("RELAYED, since the check says: {m}");
        }
        checked => println!("{:?}", checked.unwrap()),
    }
    Mac {
        apple: d,
        relays: Default::default(),
        short: m.short().to_owned(),
    }
}

async fn make(d: &Mac, spec: &Spec, a: &Artifact) -> (Identity, recur_runners::Runner) {
    let who = Identity::new();
    let r = provision::create(d, spec, a, &who, "Manager", quiet()).await;
    (who, r.unwrap())
}

/// A container's address on the network named `net`, and that network's gateway: the Mac.
fn address(name: &str, net: &str) -> (String, String) {
    let c = json(&["inspect", name]);
    let on = c[0]["status"]["networks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let n = on.iter().find(|n| n["network"] == net).expect(net);
    let ip = n["ipv4Address"]
        .as_str()
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    (ip.to_owned(), n["ipv4Gateway"].as_str().unwrap().to_owned())
}

#[tokio::test]
#[ignore = "Apple container and RECUR_TEST_LINUX"]
async fn a_box_from_nothing_to_deleted() {
    let m = Manager::new("life");
    let a = linux(1);
    let d = driver(&m, &a).await;
    let s = spec("one");
    let t = Instant::now();
    let (who, r) = make(&d, &s, &a).await;
    took("a box that answers", t);
    assert_eq!(r.machine, who.machine);
    let desk = Desk::with(&r).await;
    let seen = desk
        .terminal(
            "echo \"me-$(id -un) g-$GREETING\"; cat 'a dir/fi le'",
            "placed",
        )
        .await;
    assert!(seen.contains("me-recur g-it's $(id) \"x\""), "{seen}");

    // What the box's user runs has no capability, cannot touch the rule, and has nothing setuid.
    let status = sh(
        &d,
        "one",
        "grep CapEff /proc/self/status; grep CapEff /proc/$(pgrep -x recur-host)/status",
    )
    .await;
    assert_eq!(
        status,
        "CapEff:\t0000000000000000\nCapEff:\t0000000000000000"
    );
    let nft = sh(
        &d,
        "one",
        "nft list ruleset 2>&1; nft flush ruleset 2>&1; echo end",
    )
    .await;
    assert!(
        nft.contains("Operation not permitted") && nft.ends_with("end"),
        "{nft}"
    );
    assert_eq!(
        sh(&d, "one", "find / -xdev -type f -perm /6000 2>/dev/null").await,
        ""
    );
    let own = sh(
        &d,
        "one",
        "echo 9 > /run/recur/until; pkill -f box.sh; kill -9 1; echo done",
    )
    .await;
    assert!(
        own.contains("ermission denied") && own.ends_with("done"),
        "{own}"
    );
    println!("{}", sh(&d, "one", "uname -r; claude --version; codex --version; node --version; git --version; /opt/recur/recur-host --version").await);

    // The same again is the same box; extending only ever adds.
    let r2 = provision::create(&d, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert_eq!(r2, r);
    let now = d.describe("one").await.unwrap();
    assert_eq!(
        (now.state, &now.labels[..]),
        (State::Running, &s.labels[..])
    );
    let end = now.expires.unwrap();
    assert_eq!(d.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    assert!(d.extend("one", Duration::from_secs(3600)).await.unwrap() > end);

    let t = Instant::now();
    provision::sleep(&d, "one").await.unwrap();
    took("sleep", t);
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    assert!(matches!(
        d.connect("one").await,
        Err(Error::Transient { .. })
    ));
    let t = Instant::now();
    let dial = provision::wake(&d, "one", Duration::from_secs(600), None)
        .await
        .unwrap();
    took("wake", t);
    let woken = recur_runners::Runner {
        address: dial.address,
        ..r.clone()
    };
    Desk::with(&woken)
        .await
        .terminal("cat 'a dir/fi le'", "placed")
        .await;

    // A snapshot as the Manager prepares one (a box of its own, never with an identity), and a
    // box made of it: the host is there already, and the box's files are its own.
    let t = Instant::now();
    let mut prep = spec("prep");
    prep.files.clear();
    let snap = provision::prepare(&d, &prep, &a, None, quiet())
        .await
        .unwrap();
    took("prepare", t);
    let mut two = spec("two");
    two.source = Source::Snapshot(snap.clone());
    let t = Instant::now();
    let (_, r3) = make(&d, &two, &a).await;
    took("a box from the snapshot that answers", t);
    Desk::with(&r3)
        .await
        .terminal("cat 'a dir/fi le'", "placed")
        .await;
    assert_ne!(r3.machine, r.machine);

    let other = Apple::new(ssh().as_deref(), "someoneelse").unwrap();
    assert!(other.list().await.unwrap().is_empty());
    assert!(matches!(
        other.describe("one").await,
        Err(Error::NotFound(_))
    ));

    let t = Instant::now();
    for id in ["one", "two", "prep"] {
        d.delete(id).await.unwrap();
        d.delete(id).await.unwrap();
    }
    took("delete", t);
    d.delete_snapshot(&snap).await.unwrap();
    assert!(d.list().await.unwrap().is_empty());
    for kind in ["container", "volume", "network"] {
        assert_eq!(m.left(kind), Vec::<String>::new(), "{kind} left");
    }
}

#[tokio::test]
#[ignore = "Apple container, the network and RECUR_TEST_LINUX"]
async fn a_box_reaches_what_it_may() {
    let m = Manager::new("net");
    let a = linux(1);
    let d = driver(&m, &a).await;
    make(&d, &spec("one"), &a).await;
    make(&d, &spec("two"), &a).await;

    // Through the gate: allowed names over TLS, and nothing else.
    let code = async |url: &str| {
        let script = format!("curl -s -o /dev/null -m 15 -w '%{{http_code}}' '{url}'");
        sh(&d, "one", &script).await
    };
    assert_eq!(code("https://api.github.com/zen").await, "200");
    assert_eq!(
        code("https://registry.npmjs.org/left-pad/latest").await,
        "200"
    );
    for (url, why) in [
        ("https://example.com/", "not on the list"),
        ("http://github.com/", "no TLS"),
        ("https://1.1.1.1/", "an address"),
        ("https://github.com:8443/", "another port"),
    ] {
        let got = code(url).await;
        assert!(got == "000" || got == "403", "{why}: {got}");
    }

    // Around the gate there is nothing: not this Mac, on its address on the box's own network or
    // its LAN one, not the LAN, not the other box or the gates, not DNS, not IPv6.
    let short = m.short();
    let net = |id: &str| format!("recur-net-{short}-{id}");
    let (gate_one, mac) = address(&format!("recur-gate-{short}-one"), &net("one"));
    let (box_two, _) = address(&format!("recur-box-{short}-two"), &net("two"));
    let (gate_two, _) = address(&format!("recur-gate-{short}-two"), &net("two"));
    let (gate_two_out, _) = address(
        &format!("recur-gate-{short}-two"),
        &format!("recur-out-{short}"),
    );

    // A listener on every address of this Mac, which nothing from the box may reach.
    let here = ssh().is_none().then(|| {
        let l = TcpListener::bind("0.0.0.0:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let reached = Arc::new(AtomicU32::new(0));
        let counted = reached.clone();
        std::thread::spawn(move || {
            loop {
                if let Ok((mut s, _)) = l.accept() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let _ = s.read(&mut [0; 1]);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let lan = Command::new("ipconfig")
            .args(["getifaddr", "en0"])
            .output()
            .unwrap();
        (
            port,
            String::from_utf8_lossy(&lan.stdout).trim().to_owned(),
            reached,
        )
    });
    let mut tries = vec![
        "1.1.1.1:443".to_owned(),
        "192.168.0.1:80".to_owned(),
        "169.254.169.254:80".to_owned(),
        format!("{mac}:22"),
        format!("{mac}:53"),
        format!("{mac}:5000"),
        format!("{mac}:7000"),
        format!("{gate_one}:7000"),
        format!("{box_two}:7391"),
        format!("{gate_two}:3128"),
        format!("{gate_two}:7000"),
        format!("{gate_two_out}:3128"),
        format!("{gate_two_out}:7000"),
    ];
    if let Some((port, lan, _)) = &here {
        tries.push(format!("{mac}:{port}"));
        if !lan.is_empty() {
            tries.push(format!("{lan}:{port}"));
        }
    }
    let script = format!(
        "export HTTPS_PROXY= https_proxy= HTTP_PROXY= http_proxy=; \
         for t in {}; do timeout 3 bash -c \"echo > /dev/tcp/${{t%:*}}/${{t##*:}}\" 2>/dev/null && echo reached $t; done; \
         getent hosts example.com && echo resolved; \
         timeout 3 bash -c 'echo > /dev/udp/8.8.8.8/53' 2>/dev/null && echo udp; \
         awk '$6 != \"lo\" && $1 !~ /^fe80/' /proc/net/if_inet6; echo end",
        tries.join(" ")
    );
    println!("TRIED {}", tries.join(" "));
    assert_eq!(sh(&d, "one", &script).await, "end");
    // The same way does reach what the rule lets through, so the above is not for nothing.
    let control = format!("timeout 3 bash -c 'echo > /dev/tcp/{gate_one}/3128' && echo reached");
    assert_eq!(sh(&d, "one", &control).await, "reached");

    // The rule changes at once: closed, the gate refuses what it let through.
    d.set_network("one", &Network::default()).await.unwrap();
    let got = code("https://api.github.com/zen").await;
    assert!(got == "000" || got == "403", "{got}");

    if let Some((port, _, reached)) = &here {
        assert_eq!(
            reached.load(Ordering::SeqCst),
            0,
            "the box reached this Mac"
        );
        // Where the rule is weaker than Docker's: root in the box can remove it, and then reaches
        // this Mac. Should this stop holding, `container` keeps the Mac off a network itself.
        let root = Exec {
            script: &format!(
                "nft delete table inet recur && timeout 3 bash -c 'echo > /dev/tcp/{mac}/{port}' && echo reached"
            ),
            root: true,
            limit: Duration::from_secs(30),
        };
        let opened = d.exec("one", root).await.unwrap().text;
        println!("ROOT IN THE BOX: {}", opened.trim());
        assert_eq!(opened.trim(), "reached");
        crate::rig::until("this Mac's listener to see it", 5, || {
            reached.load(Ordering::SeqCst) >= 1
        });
    }
}
