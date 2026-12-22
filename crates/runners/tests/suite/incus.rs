//! The Incus driver and its setup on a real server: `RECUR_TEST_INCUS` is its ssh name, which has to
//! work without a question. A Debian 13 machine of OrbStack will do: Incus runs containers nested
//! there, and it has no KVM for VMs. Everything made is the test Manager's and removed at the end.
//!
//! `RECUR_TEST_INCUS=me@host cargo nextest run -p recur-runners --run-ignored only --no-capture -E 'test(incus::)'`

use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use recur_runners::Artifact;
use recur_runners::driver::{
    Access, DEFAULT_DOMAINS, Driver, Error, Exec, File, Network, Size, Source, Spec, State,
};
use recur_runners::incus::{Incus, setup};
use recur_runners::ssh::SshName;

use crate::rig::run;

fn host() -> String {
    std::env::var("RECUR_TEST_INCUS").expect("RECUR_TEST_INCUS")
}

/// A shell on the server, outside Incus.
fn on_server(script: &str) -> String {
    let out = run(Command::new("ssh").args(["-o", "BatchMode=yes", &host(), script]));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A host that only says its version: the driver's part ends where `recur-host` starts.
fn artifact() -> Artifact {
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), "#!/bin/sh\necho 0.0.1+incus\n").unwrap();
    }
    Artifact::local(dir.path(), "0.0.1+incus", 1).unwrap()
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

async fn sh(d: &Incus, id: &str, script: &str, root: bool) -> String {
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

#[tokio::test]
#[ignore = "RECUR_TEST_INCUS"]
async fn setup_then_a_box_from_nothing_to_removed() {
    let ssh = SshName::parse(&host()).unwrap();
    let t = Instant::now();
    let plan = setup::plan(&setup::probe(&ssh).await.unwrap());
    took("probe", t);
    println!("{plan:#?}");
    if !plan.commands.is_empty() {
        println!("TERMINAL: {}", plan.terminal(&ssh));
        let t = Instant::now();
        let done = setup::apply(&ssh, &plan).await.unwrap();
        took("setup", t);
        println!("{done:#?}");
        assert!(done.commands.is_empty(), "{done:#?}");
    }
    let again = setup::plan(&setup::probe(&ssh).await.unwrap());
    assert!(
        again.commands.is_empty() && again.found.iter().take(4).all(|(_, ok, _)| *ok),
        "{again:#?}"
    );

    let manager = format!("test{}", std::process::id());
    let mut d = Incus::new(&host(), &manager).unwrap();
    println!("{:?}", d.check().await.unwrap());
    let t = Instant::now();
    d.build(&artifact()).await.unwrap();
    took("the image", t);

    let _clean = Clean(manager.clone());
    lifecycle(&d).await;
    let t = Instant::now();
    let gone = d.remove_all(true).await.unwrap();
    took("remove", t);
    println!("removed: {gone:#?}");
    let left = on_server(&format!(
        "incus list -f csv -c n user.recur.manager={manager}; incus network list -f csv | grep -E '^(rb-|ro-)'; incus network acl list -f csv | grep recur-; incus image list -f csv | grep recur-"
    ));
    assert_eq!(left, "", "left on the server");
}

/// Removes what the test Manager made, also when the test failed.
struct Clean(String);

impl Drop for Clean {
    fn drop(&mut self) {
        // To look at what failed.
        if std::env::var_os("RECUR_TEST_INCUS_KEEP").is_some() {
            return;
        }
        let m = &self.0;
        on_server(&format!(
            "for i in $(incus list -f csv -c n user.recur.manager={m}); do incus delete -f $i; done; \
             for n in $(incus network list -f csv -c n | sort); do [ \"$(incus network get $n user.recur.manager 2>/dev/null)\" = {m} ] && incus network delete $n; done; \
             for a in $(incus network acl list -f csv | cut -d, -f1); do [ \"$(incus network acl get $a user.recur.manager 2>/dev/null)\" = {m} ] && incus network acl delete $a; done; \
             for f in $(incus image list -f csv -c f); do [ \"$(incus image get-property $f recur.manager 2>/dev/null)\" = {m} ] && incus image delete $f; done"
        ));
    }
}

async fn lifecycle(d: &Incus) {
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
    // Unprivileged: root in the box is nobody on the server.
    let root = sh(
        d,
        "one",
        "awk '{print $1, $2}' /proc/self/uid_map; echo 9 > /run/recur/until.x && echo wrote",
        false,
    )
    .await;
    assert!(
        root.starts_with("0 1000000") && !root.ends_with("wrote"),
        "{root}"
    );
    println!("{}", sh(d, "one", "node --version; git --version; claude --version; codex --version; opencode --version; systemctl is-active recur-box", false).await);

    // What the box reaches: only the gate, and through it only allowed domains over TLS.
    let server: Vec<String> = on_server("hostname -I; ip route | awk '/default/{print $3}'")
        .split_whitespace()
        .filter(|a| a.contains('.'))
        .map(str::to_owned)
        .collect();
    println!("the server's addresses and its LAN gateway: {server:?}");
    let two_ip = sh(
        d,
        "two",
        "ip -4 -o addr show eth0 | awk '{print $4}' | cut -d/ -f1",
        true,
    )
    .await;
    let gw = sh(
        d,
        "one",
        "ip -4 -o addr show eth0 | awk '{print $4}' | cut -d/ -f1 | sed 's/\\.[0-9]*$/.1/'",
        true,
    )
    .await;
    let mut targets: Vec<String> = server
        .iter()
        .flat_map(|a| [format!("{a}:22"), format!("{a}:80"), format!("{a}:8443")])
        .collect();
    targets.extend([
        format!("{gw}:22"),
        format!("{gw}:53"),
        format!("{two_ip}:7391"),
        "1.1.1.1:443".into(),
        "8.8.8.8:53".into(),
        "192.168.1.1:80".into(),
    ]);
    let script = format!(
        "export HTTPS_PROXY= https_proxy= HTTP_PROXY= http_proxy=; ip route; ip -6 addr show scope global; \
         for t in {}; do timeout 3 bash -c \"echo > /dev/tcp/${{t%:*}}/${{t##*:}}\" 2>/dev/null && echo reached $t; done; \
         getent hosts example.com && echo resolved; echo end",
        targets.join(" ")
    );
    let direct = sh(d, "one", &script, false).await;
    println!("direct from the box:\n{direct}");
    assert!(
        !direct.contains("reached") && !direct.contains("resolved") && direct.ends_with("end"),
        "{direct}"
    );
    assert!(
        !direct.contains("default"),
        "a box has no route out: {direct}"
    );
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
    d.set_network(
        "one",
        &Network {
            access: Access::Open,
        },
    )
    .await
    .unwrap();
    assert_eq!(code("https://example.com/").await, "200");
    for to in server.iter().map(String::as_str).chain([
        "127.0.0.1",
        "localhost",
        gw.as_str(),
        two_ip.as_str(),
    ]) {
        let got = sh(
            d,
            "one",
            &format!("curl -s -o /dev/null -m 10 -w '%{{http_code}}' https://{to}:22/"),
            false,
        )
        .await;
        assert!(
            got == "000" || got == "403" || got == "502",
            "{to} through the gate: {got}"
        );
    }
    d.set_network("one", &Network::only(DEFAULT_DOMAINS))
        .await
        .unwrap();
    assert_ne!(code("https://example.com/").await, "200");

    // Dialed over ssh, at the gate's port on the server's loopback.
    sh(d, "one", "(setsid node -e 'require(\"net\").createServer(s=>s.end(\"hello from the box\\n\")).listen(7391)' </dev/null >/dev/null 2>&1 &); sleep 1", false).await;
    let dial = d.connect("one").await.unwrap();
    let (name, port) = SshName::of_address(&dial.address).unwrap();
    println!("dial {} -> {name} {port}", dial.address);
    // Open for a moment: a closed input ends the forward before the box answers.
    let dial = format!(
        "sleep 3 | ssh -o BatchMode=yes -W 127.0.0.1:{port} {}",
        host()
    );
    let out = run(Command::new("sh").args(["-c", &dial]));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello from the box\n");
    let published = on_server(&format!("ss -Hltn 'sport = :{port}' | awk '{{print $4}}'"));
    assert_eq!(published, format!("127.0.0.1:{port}"));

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
    d.connect("one").await.unwrap();

    // It ends by itself at its time.
    sh(
        d,
        "two",
        "date -d @$(( $(date +%s) + 3 )) +%s > /run/recur/until",
        true,
    )
    .await;
    let until = Instant::now() + Duration::from_secs(60);
    while d.describe("two").await.unwrap().state != State::Asleep {
        assert!(Instant::now() < until, "two did not stop at its time");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let t = Instant::now();
    let snap = d.snapshot("one").await.unwrap();
    took("snapshot", t);
    let three = Spec {
        source: Source::Snapshot(snap.clone()),
        ..spec("three")
    };
    d.create(&three).await.unwrap();
    assert_eq!(sh(d, "three", "cat 'a dir/fi le'", false).await, "placed");
    d.delete_snapshot(&snap).await.unwrap();

    for id in ["one", "two", "three"] {
        d.delete(id).await.unwrap();
        d.delete(id).await.unwrap();
    }
    assert!(d.list().await.unwrap().is_empty());
}
