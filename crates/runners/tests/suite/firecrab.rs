//! The Firecrab driver and its setup on a real machine with KVM: `RECUR_TEST_FIRECRAB` is a Linux
//! server's ssh name, which has to work without a question, or `here` for this machine (a Linux
//! one, or a Mac with M3 or later in microManager). Everything made is the test Manager's and
//! removed at the end, also when the test fails, unless `RECUR_TEST_KEEP` is set.
//!
//! `RECUR_TEST_FIRECRAB=me@host cargo nextest run -p recur-runners --run-ignored only --no-capture -E 'test(firecrab::)'`

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use recur_runners::Artifact;
use recur_runners::driver::{
    Access, DEFAULT_DOMAINS, Driver, Error, Exec, File, Network, Size, Source, Spec, State,
};
use recur_runners::firecrab::{Firecrab, setup};
use recur_runners::ssh::SshName;

use crate::rig::run;

fn at() -> Option<String> {
    let at = std::env::var("RECUR_TEST_FIRECRAB").expect("RECUR_TEST_FIRECRAB");
    (at != "here").then_some(at)
}

/// A shell where Firecrab runs.
fn there(script: &str) -> String {
    let out = match at() {
        Some(h) => run(Command::new("ssh").args(["-o", "BatchMode=yes", &h, script])),
        None if cfg!(target_os = "macos") => {
            run(Command::new("firecrab").args(["service", "shell", "--", "sh", "-c", script]))
        }
        None => run(Command::new("sh").args(["-c", script])),
    };
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A host that only says its version: the driver's part ends where `recur-host` starts.
fn artifact() -> Artifact {
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), "#!/bin/sh\necho 0.0.1+firecrab\n").unwrap();
    }
    Artifact::local(dir.path(), "0.0.1+firecrab", 1).unwrap()
}

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 1,
            memory_mb: 1024,
        },
        vm: false,
        max_run: Duration::from_secs(900),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("GREETING".into(), "it's $(id)".into())],
        files: Vec::new(),
        labels: vec![("workspace".into(), "w1".into())],
    }
}

async fn sh(d: &Firecrab, id: &str, script: &str, root: bool) -> String {
    let exec = Exec {
        script,
        root,
        limit: Duration::from_secs(120),
    };
    d.exec(id, exec).await.unwrap().text.trim().to_owned()
}

fn took(what: &str, from: Instant) {
    println!("TIME {what}: {:.1} s", from.elapsed().as_secs_f64());
}

/// Deletes the test's boxes, also when it failed.
struct Clean(Arc<Firecrab>);

impl Drop for Clean {
    fn drop(&mut self) {
        if std::env::var_os("RECUR_TEST_KEEP").is_some() {
            return;
        }
        let d = self.0.clone();
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                for s in d.list().await.unwrap_or_default() {
                    let _ = d.delete(&s.id).await;
                }
            })
        })
        .join();
    }
}

#[tokio::test]
#[ignore = "RECUR_TEST_FIRECRAB"]
async fn setup_then_boxes_from_nothing_to_deleted() {
    let ssh = at().map(|h| SshName::parse(&h).unwrap());
    let t = Instant::now();
    let plan = setup::plan(&setup::probe(ssh.as_ref()).await.unwrap(), ssh.is_some());
    took("probe", t);
    println!("{plan:#?}");
    if !plan.commands.is_empty() {
        println!("TERMINAL: {}", setup::terminal(ssh.as_ref(), &plan));
        let t = Instant::now();
        let done = setup::apply(ssh.as_ref(), &plan).await.unwrap();
        took("setup", t);
        assert!(done.commands.is_empty(), "{done:#?}");
    }

    let manager = format!("test{}", std::process::id());
    let mut d = Firecrab::new(at().as_deref(), &manager).unwrap();
    println!("{:?}", d.check().await.unwrap());
    let t = Instant::now();
    d.build(&artifact()).await.unwrap();
    took("the image", t);
    let d = Arc::new(d);
    let _clean = Clean(d.clone());
    lifecycle(&d).await;
}

async fn lifecycle(d: &Firecrab) {
    let t = Instant::now();
    let one = d.create(&spec("one")).await.unwrap();
    took("a box", t);
    assert_eq!(
        (one.state, &one.labels[..]),
        (State::Running, &spec("one").labels[..])
    );
    d.create(&spec("two")).await.unwrap();
    assert_eq!(d.create(&spec("one")).await.unwrap().expires, one.expires);

    assert_eq!(
        sh(d, "one", "echo \"$(id -un) $HOME $GREETING\"", false).await,
        "recur /home/recur it's $(id)"
    );
    let files = [File {
        path: "a dir/fi le".into(),
        content: b"placed".to_vec(),
        mode: 0o640,
    }];
    d.put("one", &files).await.unwrap();
    let big = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(big.path(), vec![7u8; 3 << 20]).unwrap();
    d.upload("one", big.path(), ".big").await.unwrap();
    assert_eq!(
        sh(
            d,
            "one",
            "cat 'a dir/fi le'; stat -c ' %a %U' 'a dir/fi le'; wc -c < .big",
            false
        )
        .await,
        "placed 640 recur\n3145728"
    );
    // The box's user cannot move its end.
    let moved = sh(d, "one", "echo 9 > /run/recur/until && echo wrote", false).await;
    assert!(!moved.ends_with("wrote"), "{moved}");
    println!(
        "{}",
        sh(
            d,
            "one",
            "uname -r; node --version; git --version; claude --version; codex --version",
            false
        )
        .await
    );

    // What the box reaches by itself: nothing. Through its gate: allowed domains over TLS.
    let server: Vec<String> = there("hostname -I; ip route | awk '/default/{print $3}'")
        .split_whitespace()
        .filter(|a| a.contains('.'))
        .map(str::to_owned)
        .collect();
    println!("the server's addresses and its LAN gateway: {server:?}");
    let ip = "ip -4 -o addr show eth0 | awk '{print $4}' | cut -d/ -f1";
    let two = sh(d, "two", ip, true).await;
    let gw = sh(d, "one", &format!("{ip} | sed 's/\\.[0-9]*$/.1/'"), true).await;
    let two_gate = sh(d, "two", &format!("{ip} | sed 's/\\.[0-9]*$/.2/'"), true).await;
    let mut targets: Vec<String> = server
        .iter()
        .flat_map(|a| [format!("{a}:22"), format!("{a}:80"), format!("{a}:5523")])
        .collect();
    targets.extend([
        format!("{gw}:22"),
        format!("{gw}:53"),
        format!("{gw}:80"),
        format!("{gw}:5523"),
        format!("{two}:7391"),
        format!("{two_gate}:3128"),
        "1.1.1.1:443".into(),
        "8.8.8.8:53".into(),
        "169.254.169.254:80".into(),
        "192.168.1.1:80".into(),
    ]);
    let script = format!(
        "export HTTPS_PROXY= https_proxy= HTTP_PROXY= http_proxy=; ip route; \
         for t in {}; do (timeout 3 bash -c \"echo > /dev/tcp/${{t%:*}}/${{t##*:}}\" 2>/dev/null && echo reached $t) & done; wait; \
         getent hosts example.com && echo resolved; echo end",
        targets.join(" ")
    );
    for root in [false, true] {
        let direct = sh(d, "one", &script, root).await;
        println!("direct from the box (root {root}):\n{direct}");
        assert!(
            !direct.contains("reached") && !direct.contains("resolved") && direct.ends_with("end"),
            "{direct}"
        );
    }
    let code = async |url: &str| {
        sh(
            d,
            "one",
            &format!("curl -s -o /dev/null -m 20 -w '%{{http_code}}' '{url}'"),
            false,
        )
        .await
    };
    assert_eq!(code("https://api.github.com/zen").await, "200");
    let to_server = format!("https://{}/", server[0]);
    for (url, why) in [
        ("https://example.com/", "not on the list"),
        ("http://github.com/", "no TLS"),
        ("https://1.1.1.1/", "an address"),
        (to_server.as_str(), "the server"),
    ] {
        let got = code(url).await;
        assert!(got == "000" || got == "403", "{why}: {got}");
    }
    let open = Network {
        access: Access::Open,
    };
    d.set_network("one", &open).await.unwrap();
    assert_eq!(code("https://example.com/").await, "200");
    for to in
        server
            .iter()
            .map(String::as_str)
            .chain(["127.0.0.1", "localhost", &gw, &two, &two_gate])
    {
        let got = code(&format!("https://{to}:22/")).await;
        assert!(
            got == "000" || got == "403" || got == "502",
            "{to} through the gate: {got}"
        );
    }
    d.set_network("one", &Network::only(DEFAULT_DOMAINS))
        .await
        .unwrap();
    assert_ne!(code("https://example.com/").await, "200");

    // Dialed at the forward on the server's loopback, and refused at its other addresses.
    sh(d, "one", "(setsid node -e 'require(\"net\").createServer(s=>s.end(\"hello from the box\\n\")).listen(7391)' </dev/null >/dev/null 2>&1 &); sleep 1", false).await;
    let dial = d.connect("one").await.unwrap().address;
    let port = dial.rsplit([':', '=']).next().unwrap().to_owned();
    println!("dial {dial}");
    let from = |addr: &str| {
        there(&format!(
            "curl -s -m 5 telnet://{addr}:{port} </dev/null; echo"
        ))
    };
    assert_eq!(from("127.0.0.1"), "hello from the box");
    for a in &server[..server.len().saturating_sub(1)] {
        assert_eq!(from(a), "", "the forward answers at {a}");
    }

    let end = d.describe("one").await.unwrap().expires.unwrap();
    assert_eq!(d.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    assert!(
        d.extend("one", Duration::from_secs(3600)).await.unwrap() > end + Duration::from_secs(2000)
    );
    let t = Instant::now();
    d.sleep("one").await.unwrap();
    took("sleep", t);
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    assert!(matches!(
        d.connect("one").await,
        Err(Error::Transient { .. })
    ));
    let t = Instant::now();
    let woken = d.wake("one", Duration::from_secs(600)).await.unwrap();
    took("wake", t);
    assert!(woken.expires.unwrap() < SystemTime::now() + Duration::from_secs(610));
    assert_eq!(sh(d, "one", "cat 'a dir/fi le'", false).await, "placed");

    // Firecrab's pause, which the driver does not use, measured for what it would give.
    let vm = there(
        "curl -fsS http://127.0.0.1:5523/api/vms | tr '{' '\\n' | grep -o '\"id\":\"[^\"]*\",\"name\":\"recur-[0-9a-f]*\",' | head -1 | cut -d'\"' -f4",
    );
    for what in ["pause", "resume"] {
        let t = Instant::now();
        there(&format!(
            "curl -fsS -X POST http://127.0.0.1:5523/api/vms/{vm}/{what} >/dev/null"
        ));
        took(what, t);
    }

    // It ends by itself at its time.
    sh(
        d,
        "two",
        "echo $(( $(date +%s) + 3 )) > /run/recur/until",
        true,
    )
    .await;
    let until = Instant::now() + Duration::from_secs(90);
    while d.describe("two").await.unwrap().state != State::Asleep {
        assert!(Instant::now() < until, "two did not stop at its time");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(matches!(d.snapshot("one").await, Err(Error::Rejected(_))));

    for id in ["one", "two"] {
        let t = Instant::now();
        d.delete(id).await.unwrap();
        took("delete", t);
        d.delete(id).await.unwrap();
    }
    assert!(d.list().await.unwrap().is_empty());
}
