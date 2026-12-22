//! Against [`super::fake`].

use std::time::Duration;

use super::fake::Fake;
use super::*;
use crate::driver::{DEFAULT_DOMAINS, Size};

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
        files: Vec::new(),
        labels: vec![("workspace".into(), "w1".into())],
    }
}

fn artifact() -> Artifact {
    let dir = tempfile::tempdir().unwrap().keep();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.join(f), f).unwrap();
    }
    Artifact::local(&dir, "1.0.0", 1).unwrap()
}

async fn built(fake: &std::sync::Arc<Fake>) -> Apple {
    let mut d = fake.driver("mgr1");
    let image = d.build(&artifact()).await.unwrap();
    assert!(image.starts_with("recur-box-mgr1:"), "{image}");
    d
}

fn read(path: impl AsRef<std::path::Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The words of the last call that began so.
fn call(fake: &Fake, start: &str) -> String {
    let st = fake.state.lock();
    let found = st.calls.iter().rev().find(|c| c.starts_with(start));
    found.cloned().unwrap_or_default()
}

fn address(fake: &Fake, container: &str, net: &str) -> String {
    let st = fake.state.lock();
    let c = &st.containers[container];
    c.addresses
        .iter()
        .find(|(n, _)| n == net)
        .unwrap()
        .1
        .clone()
}

#[tokio::test]
async fn a_box_from_nothing_to_deleted() {
    let fake = Fake::new();
    let d = built(&fake).await;
    let account = d.check().await.unwrap();
    assert_eq!(
        account.name,
        "Apple container 1.7.1 on this Mac: macOS 26.3.1, Apple M2 Pro. Apple container's DNS server isn't responding on this Mac, so image builds and sandbox gates use the Mac's own DNS server, 192.168.1.1."
    );
    assert_eq!((account.arch, account.running), ("arm64", 0));

    let s = d.create(&spec("one")).await.unwrap();
    assert_eq!(s.state, State::Running);
    assert_eq!(s.labels, vec![("workspace".into(), "w1".into())]);
    let left = s
        .expires
        .unwrap()
        .duration_since(SystemTime::now())
        .unwrap();
    assert!(left > Duration::from_secs(890), "{left:?}");

    // The box: its own host-only network, no DNS, KILL and NET_ADMIN only.
    let (bx, gate, net) = (
        "recur-box-mgr1-one",
        "recur-gate-mgr1-one",
        "recur-net-mgr1-one",
    );
    assert!(call(&fake, "network create --internal").ends_with(net));
    let made = call(&fake, &format!("create --name {bx}"));
    for words in [
        "--network recur-net-mgr1-one --no-dns --init -w / --cap-drop ALL --cap-add KILL --cap-add NET_ADMIN --cpus 2 --memory 2048M",
        "-v recur-home-mgr1-one:/home/recur",
        "-e HTTPS_PROXY=http://gate:3128",
        "-e GREETING=it's $(id) \"x\"",
        "-l build.recur.label.workspace=w1",
        "sh /opt/recur/fence.sh 900",
    ] {
        assert!(made.contains(words), "{words} in {made}");
    }
    // Its home has the image's, not an empty disk's.
    assert_eq!(
        read(fake.volume("recur-home-mgr1-one").join(".profile")),
        "# recur\n"
    );
    // The gate: on the NAT network first, so its published port reaches it, and Recur's image.
    let made = call(&fake, &format!("create --name {gate}"));
    assert!(made.contains("--network recur-out-mgr1 --network recur-net-mgr1-one --cap-drop ALL --read-only -w / -u recur"), "{made}");
    assert!(made.contains("--dns 192.168.1.1"), "{made}");
    assert!(made.contains(&format!(
        "-p 127.0.0.1:{}:7000 recur-box-mgr1:",
        port(gate, 0)
    )));
    assert_eq!(
        fake.state.lock().networks["recur-out-mgr1"]["configuration"]["mode"],
        "nat"
    );

    // The fence lets the gate's two ports through, and names it; the gate knows the box.
    let (at_gate, at_box) = (address(&fake, gate, net), address(&fake, bx, net));
    let rules = read(fake.root(bx).join("nft"));
    for rule in [
        format!("add rule inet recur gate_out ip daddr {at_gate} tcp dport 3128 accept"),
        format!("add rule inet recur gate_in ip saddr {at_gate} tcp dport 7391 accept"),
    ] {
        assert!(rules.contains(&rule), "{rule} in {rules}");
    }
    assert!(read(fake.root(bx).join("etc/hosts")).ends_with(&format!("{at_gate} gate\n")));
    let rule = fake.volume("recur-rule-mgr1-one");
    assert_eq!(read(rule.join("box")).trim(), at_box);
    let allowed: Vec<String> = serde_json::from_str(&read(rule.join("rule"))).unwrap();
    assert_eq!(allowed, DEFAULT_DOMAINS);

    // Files, commands and time.
    let file = File {
        path: "a dir/fi le".into(),
        content: b"placed".to_vec(),
        mode: 0o640,
    };
    d.put("one", std::slice::from_ref(&file)).await.unwrap();
    let home = fake.volume("recur-home-mgr1-one");
    assert_eq!(read(home.join("a dir/fi le")), "placed");
    let mode = std::fs::metadata(home.join("a dir/fi le"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o640
    );
    let big = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(big.path(), vec![7u8; 300_000]).unwrap();
    d.upload("one", big.path(), "big").await.unwrap();
    assert_eq!(std::fs::metadata(home.join("big")).unwrap().len(), 300_000);
    let exec = |script| Exec {
        script,
        root: false,
        limit: LIMIT,
    };
    let out = d
        .exec("one", exec("cat 'a dir/fi le'; exit 3"))
        .await
        .unwrap();
    assert_eq!((out.code, out.text.as_str()), (3, "placed"));
    let later = d.extend("one", Duration::from_secs(3600)).await.unwrap();
    let shorter = d.extend("one", Duration::from_secs(60)).await.unwrap();
    assert_eq!(later, shorter);

    assert_eq!(
        d.connect("one").await.unwrap().address,
        format!("ws://127.0.0.1:{}", port(gate, 0))
    );
    d.set_network("one", &Network::default()).await.unwrap();
    assert_eq!(read(rule.join("rule")), "[]");

    // Asleep and awake: other addresses, fenced again.
    d.sleep("one").await.unwrap();
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    assert!(d.connect("one").await.is_err());
    // The Mac on another network: the gate is made again with its name server.
    fake.state.lock().resolvers = vec!["127.0.0.1", "10.0.0.53"];
    let s = d.wake("one", Duration::from_secs(600)).await.unwrap();
    let made = call(&fake, &format!("create --name {gate}"));
    assert!(made.contains("--dns 10.0.0.53"), "{made}");
    assert_eq!(s.state, State::Running);
    let again = address(&fake, gate, net);
    assert_ne!(again, at_gate);
    assert!(read(fake.root(bx).join("nft")).contains(&format!("ip daddr {again} tcp dport 3128")));
    assert_eq!(read(rule.join("box")).trim(), address(&fake, bx, net));
    assert!(read(home.join("a dir/fi le")) == "placed");

    // A snapshot, and a box made of it.
    let snap = d.snapshot("one").await.unwrap();
    assert!(snap.starts_with("recur-snap-mgr1-"), "{snap}");
    let mut two = spec("two");
    two.source = Source::Snapshot(snap.clone());
    d.create(&two).await.unwrap();
    assert_eq!(
        read(fake.volume("recur-home-mgr1-two").join("a dir/fi le")),
        "placed"
    );
    let ids = |l: Vec<Sandbox>| {
        let mut l: Vec<_> = l.into_iter().map(|s| (s.id, s.state)).collect();
        l.sort_by(|a, b| a.0.cmp(&b.0));
        l
    };
    assert_eq!(
        ids(d.list().await.unwrap()),
        [
            ("one".into(), State::Asleep),
            ("two".into(), State::Running)
        ]
    );

    // Deleting leaves nothing of this Manager's, and deleting again is done.
    d.delete("one").await.unwrap();
    d.delete("one").await.unwrap();
    d.delete_snapshot(&snap).await.unwrap();
    d.delete_snapshot(&snap).await.unwrap();
    d.delete("two").await.unwrap();
    assert!(d.list().await.unwrap().is_empty());
    let st = fake.state.lock();
    assert!(st.containers.is_empty() && st.volumes.is_empty());
    assert_eq!(st.networks.keys().collect::<Vec<_>>(), ["default"]);
}

#[tokio::test]
async fn a_lost_disk_and_another_managers_boxes() {
    let fake = Fake::new();
    let d = built(&fake).await;
    d.create(&spec("one")).await.unwrap();
    d.sleep("one").await.unwrap();

    let other = fake.driver("someoneelse");
    assert!(other.list().await.unwrap().is_empty());
    for e in [
        other.describe("one").await.unwrap_err(),
        other.sleep("one").await.unwrap_err(),
    ] {
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    }

    fake.state.lock().volumes.remove("recur-home-mgr1-one");
    assert_eq!(d.describe("one").await.unwrap().state, State::Lost);
    assert!(matches!(
        d.wake("one", Duration::from_secs(60)).await,
        Err(Error::Gone(_))
    ));
}

#[tokio::test]
async fn a_taken_port_moves_the_gate() {
    let fake = Fake::new();
    let d = built(&fake).await;
    let gate = "recur-gate-mgr1-one";
    fake.state.lock().taken.insert(port(gate, 0));
    d.create(&spec("one")).await.unwrap();
    let made = call(&fake, &format!("create --name {gate}"));
    assert!(
        made.contains(&format!("-p 127.0.0.1:{}:7000", port(gate, 1))),
        "{made}"
    );
}

#[tokio::test]
async fn what_a_box_may_not_be() {
    let fake = Fake::new();
    let d = built(&fake).await;
    fake.add_image("someone/else:1", false);
    let mut s = spec("one");
    s.source = Source::Image("someone/else:1".into());
    match d.create(&s).await {
        Err(Error::Rejected(m)) => assert!(m.contains("FROM recur-box-mgr1:"), "{m}"),
        e => panic!("{e:?}"),
    }
    fake.add_image("mine:1", true);
    s.source = Source::Image("mine:1".into());
    d.create(&s).await.unwrap();

    let long = spec(&format!("a{}", "b".repeat(LONGEST_ID)));
    let mut upper = spec("two");
    upper.labels = vec![("Workspace".into(), "w".into())];
    for s in [long, upper] {
        assert!(
            matches!(d.create(&s).await, Err(Error::Rejected(_))),
            "{s:?}"
        );
    }
}

#[tokio::test]
async fn checks_say_what_to_do() {
    let fake = Fake::new();
    let d = built(&fake).await;
    let said = async |f: &dyn Fn(&mut fake::State)| {
        let saved = {
            let mut st = fake.state.lock();
            let saved = (st.installed, st.service, st.mac, st.version, st.forwards);
            f(&mut st);
            saved
        };
        let e = d.check().await.unwrap_err().to_string();
        let mut st = fake.state.lock();
        (st.installed, st.service, st.mac, st.version, st.forwards) = saved;
        e
    };
    type Case<'a> = (&'a dyn Fn(&mut fake::State), &'a str);
    let cases: [Case; 6] = [
        (
            &|st| st.installed = false,
            "Apple container isn't installed on this Mac.\n\nInstall the signed package (container-<version>-installer-signed.pkg) from https://github.com/apple/container/releases, run `container system start --enable-kernel-install` there, then Check again.",
        ),
        (
            &|st| st.service = false,
            "Apple container's system service isn't running on this Mac.\n\nRun `container system start --enable-kernel-install` there (needed after every restart of that Mac), then Check again.",
        ),
        (
            &|st| st.mac = ["15.6", "arm64", "Apple M1"],
            "This Mac runs macOS 15.6. Apple container needs macOS 26 or later.\n\nUpdate macOS there in System Settings > General > Software Update, or use Docker.",
        ),
        (
            &|st| st.mac = ["26.1", "x86_64", "Intel(R) Core(TM) i9-9880H CPU @ 2.30GHz"],
            "This Mac has Intel(R) Core(TM) i9-9880H CPU @ 2.30GHz. Apple container only runs on Apple silicon.\n\nUse Docker on this Mac instead.",
        ),
        (
            &|st| st.forwards = false,
            "Apple container's helper doesn't have Local Network access on this Mac, so sandboxes there are unreachable.\n\nIn System Settings > Privacy & Security > Local Network on this Mac, turn on container-runtime-linux, then run `container system stop` and `container system start` there, and Check again.",
        ),
        (
            &|st| st.version = "0.4.1",
            "This Mac has Apple container 0.4.1, but Recur needs 1.7 or later.\n\nRun `container system stop`, then `/usr/local/bin/update-container.sh`, then `container system start` there.",
        ),
    ];
    for (f, want) in cases {
        assert_eq!(said(f).await, want);
    }
    d.check().await.unwrap();

    // The service stopping under a running box is something to wait out, and says what to do.
    let d = built(&fake).await;
    d.create(&spec("one")).await.unwrap();
    fake.state.lock().service = false;
    match d.describe("one").await {
        Err(Error::Transient { message, .. }) => {
            assert!(
                message.ends_with(&check::not_running(check::HERE)),
                "{message}"
            )
        }
        e => panic!("{e:?}"),
    }
}

#[test]
fn errors_have_a_kind() {
    for (said, want) in [
        (
            r#"Error: notFound: "container with ID x not found""#,
            "NotFound",
        ),
        (r#"Error: notFound: "volume not found: x""#, "NotFound"),
        (
            "Error: interrupted: \"XPC connection error: Connection invalid\"\nEnsure container system service has been started with `container system start`.",
            "Transient",
        ),
        (
            r#"Error: invalidState: "cannot exec: container is not running""#,
            "Transient",
        ),
        (r#"Error: invalidState: "volume x is in use""#, "Transient"),
        ("write error: No space left on device", "Quota"),
        ("Error: Unknown option '--pids-limit'", "Rejected"),
    ] {
        let e = check::sort(said, check::HERE);
        assert!(format!("{e:?}").starts_with(want), "{said}: {e:?}");
    }
}

#[test]
fn a_command_over_ssh_is_read_as_it_was_given() {
    let line = remote("printf", &["%s|", "a b", "it's $(id) `x` \"y\"", ""]);
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &line])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a b|it's $(id) `x` \"y\"||"
    );
    assert!(Apple::new(Some("-oProxyCommand=x"), "m").is_err());
    assert!(Apple::new(Some("me@mini"), "m;x").is_err());
}

#[test]
fn ports_are_a_gates_own() {
    let a = port("recur-gate-m-one", 0);
    assert_eq!(a, port("recur-gate-m-one", 0));
    assert_ne!(a, port("recur-gate-m-one", 1));
    assert!((20_000..60_000).contains(&a));
}

#[tokio::test]
async fn check_says_how_names_are_resolved() {
    let fake = Fake::new();
    let d = fake.driver("mgr1");
    let names = async || {
        let name = d.check().await.unwrap().name;
        name.split_once(". ").unwrap().1.to_owned()
    };
    assert_eq!(
        names().await,
        "Apple container's DNS server isn't responding on this Mac, so image builds and sandbox gates use the Mac's own DNS server, 192.168.1.1."
    );
    fake.state.lock().vm_dns = true;
    assert_eq!(
        names().await,
        "Image builds and sandbox gates use the Mac's own DNS server, 192.168.1.1."
    );
    fake.state.lock().resolvers = vec!["::1", "127.0.0.1"];
    assert_eq!(
        names().await,
        "Image builds and sandbox gates use 1.1.1.1 (Cloudflare), since this Mac has no IPv4 DNS server a sandbox can reach."
    );
    // Its probes leave nothing.
    assert_eq!(fake.state.lock().containers.len(), 0);
}
