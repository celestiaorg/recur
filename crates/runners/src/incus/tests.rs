//! Against the server of [`super::fake`].

use std::sync::Arc;
use std::time::Duration;

use super::fake::Fake;
use super::*;
use crate::driver::{DEFAULT_DOMAINS, Size};

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 3,
            memory_mb: 3000,
        },
        vm: false,
        max_run: Duration::from_secs(600),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("GREETING".into(), "it's $(id)".into())],
        files: Vec::new(),
        labels: vec![("workspace".into(), "w1".into())],
    }
}

fn artifact() -> Artifact {
    artifact_of("1.0.0")
}

fn artifact_of(version: &str) -> Artifact {
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), format!("{f} {version}")).unwrap();
    }
    Artifact::local(dir.path(), version, 1).unwrap()
}

async fn driver(fake: &Arc<Fake>) -> Incus {
    driver_of(fake, &artifact()).await
}

async fn driver_of(fake: &Arc<Fake>, a: &Artifact) -> Incus {
    let mut d = Incus::with(fake.clone(), "Manager-1").unwrap();
    d.build(a).await.unwrap();
    d
}

async fn sh(d: &Incus, id: &str, script: &str, root: bool) -> Output {
    let exec = Exec {
        script,
        root,
        limit: Duration::from_secs(10),
    };
    d.exec(id, exec).await.unwrap()
}

#[tokio::test]
async fn a_box_from_nothing_to_deleted() {
    let (fake, a) = (Fake::new(), artifact());
    let d = driver_of(&fake, &a).await;
    let image = d.image.clone().unwrap();
    assert!(image.starts_with("recur-box-"), "{image}");
    assert_eq!(fake.count("launch images:debian/13"), 1);
    // Built once; the build container is gone.
    driver_of(&fake, &a).await;
    assert_eq!(fake.count("launch images:debian/13"), 1);
    assert!(
        !fake
            .world
            .lock()
            .instances
            .keys()
            .any(|n| n.contains("build"))
    );

    let s = spec("one");
    let made = d.create(&s).await.unwrap();
    assert_eq!(
        (made.state, &made.labels[..]),
        (State::Running, &s.labels[..])
    );
    let soon = SystemTime::now() + Duration::from_secs(600);
    let end = made.expires.unwrap();
    assert!(end <= soon + Duration::from_secs(2) && end + Duration::from_secs(10) > soon);
    {
        let w = fake.world.lock();
        let names = d.names("one").unwrap();
        let bx = &w.instances[&names.bx];
        assert_eq!(bx.config["limits.cpu"], "3");
        assert_eq!(bx.config["limits.memory"], "3000MiB");
        assert_eq!(bx.config["user.recur.sandbox"], "one");
        assert!(bx.config["environment.HTTPS_PROXY"].ends_with(".2:3128"));
        assert_eq!(bx.up, ["box"]);
        assert_eq!(w.instances[&names.gate].up, ["gate"]);
        assert_eq!(w.instances[&names.gate].image, image);
    }
    // The same again is the same box, and nothing is made twice.
    let inits = fake.count("init");
    assert_eq!(d.create(&s).await.unwrap().state, State::Running);
    assert_eq!(fake.count("init"), inits);

    let out = sh(
        &d,
        "one",
        "echo \"$GREETING\" \"$HOME\"; echo err >&2; exit 3",
        false,
    )
    .await;
    assert_eq!(out.code, 3);
    assert!(
        out.text.starts_with("it's $(id) ") && out.text.contains("home/recur\nerr"),
        "{}",
        out.text
    );
    let files = [File {
        path: "a dir/fi le".into(),
        content: b"placed".to_vec(),
        mode: 0o640,
    }];
    d.put("one", &files).await.unwrap();
    let big = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(big.path(), vec![7u8; 300_000]).unwrap();
    d.upload("one", big.path(), ".big").await.unwrap();
    let seen = sh(&d, "one", "cat 'a dir/fi le'; echo; wc -c < .big; stat -c %a 'a dir/fi le' 2>/dev/null || stat -f %Lp 'a dir/fi le'", false).await;
    assert_eq!(
        seen.text.split_whitespace().collect::<Vec<_>>(),
        ["placed", "300000", "640"]
    );

    // Extending only ever adds.
    assert_eq!(d.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    let later = d.extend("one", Duration::from_secs(3600)).await.unwrap();
    assert!(later > end + Duration::from_secs(2000));
    assert_eq!(d.describe("one").await.unwrap().expires, Some(later));

    d.set_network("one", &Network::only(&["github.com"]))
        .await
        .unwrap();
    {
        let w = fake.world.lock();
        let gate = &w.instances[&d.names("one").unwrap().gate];
        let rule = std::fs::read_to_string(gate.dir.join("gate/rule")).unwrap();
        assert_eq!(rule, "[\"github.com\"]");
    }
    let dial = d.connect("one").await.unwrap();
    assert!(
        dial.address.starts_with("ssh://me@fake?port="),
        "{}",
        dial.address
    );

    d.sleep("one").await.unwrap();
    d.sleep("one").await.unwrap();
    let asleep = d.describe("one").await.unwrap();
    assert_eq!((asleep.state, asleep.expires), (State::Asleep, None));
    assert!(matches!(
        d.connect("one").await,
        Err(Error::Transient { .. })
    ));
    assert!(d.extend("one", Duration::from_secs(60)).await.is_err());
    // Looking wakes nothing.
    let all = d.list().await.unwrap();
    assert_eq!(
        (all.len(), all[0].state, &*all[0].id),
        (1, State::Asleep, "one")
    );

    let woken = d.wake("one", Duration::from_secs(900)).await.unwrap();
    assert_eq!(woken.state, State::Running);
    assert!(woken.expires.unwrap() < SystemTime::now() + Duration::from_secs(910));
    d.connect("one").await.unwrap();
    assert_eq!(
        fake.world.lock().instances[&d.names("one").unwrap().bx].up,
        ["box"]
    );

    // Another process that only knows the Manager finds it; another Manager does not.
    let again = Incus::with(fake.clone(), "manager-1").unwrap();
    assert_eq!(again.list().await.unwrap().len(), 1);
    let other = Incus::with(fake.clone(), "someone-else").unwrap();
    assert!(other.list().await.unwrap().is_empty());
    assert!(matches!(
        other.describe("one").await,
        Err(Error::NotFound(_))
    ));

    d.delete("one").await.unwrap();
    d.delete("one").await.unwrap();
    assert!(d.list().await.unwrap().is_empty());
    let w = fake.world.lock();
    assert!(w.instances.is_empty() && w.taken.is_empty());
    assert_eq!(
        w.networks.len(),
        1,
        "only the shared one: {:?}",
        w.networks.keys()
    );
    assert_eq!(w.acls.len(), 1, "only the shared one: {:?}", w.acls.keys());
}

#[tokio::test]
async fn another_version_replaces_the_image() {
    let fake = Fake::new();
    driver(&fake).await;
    let d = driver_of(&fake, &artifact_of("1.0.1")).await;
    assert_eq!(fake.count("launch images:debian/13"), 2);
    let w = fake.world.lock();
    assert_eq!(w.images.len(), 1);
    assert_eq!(w.images.values().next().unwrap().alias, d.image.unwrap());
}

#[tokio::test]
async fn a_snapshot_outlives_its_box() {
    let fake = Fake::new();
    let d = driver(&fake).await;
    d.create(&spec("one")).await.unwrap();
    d.put(
        "one",
        &[File {
            path: "kept".into(),
            content: b"x".to_vec(),
            mode: 0o600,
        }],
    )
    .await
    .unwrap();
    let snap = d.snapshot("one").await.unwrap();
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    d.delete("one").await.unwrap();
    let from = Spec {
        source: Source::Snapshot(snap.clone()),
        ..spec("two")
    };
    d.create(&from).await.unwrap();
    {
        let w = fake.world.lock();
        let names = d.names("two").unwrap();
        assert_eq!(w.instances[&names.bx].image, snap);
        assert_eq!(w.instances[&names.gate].image, d.image.clone().unwrap());
    }
    let other = Incus::with(fake.clone(), "someone-else").unwrap();
    assert!(other.delete_snapshot(&snap).await.is_err());
    d.delete_snapshot(&snap).await.unwrap();
    d.delete_snapshot(&snap).await.unwrap();
    let gone = Spec {
        source: Source::Snapshot(snap),
        ..spec("three")
    };
    assert!(matches!(d.create(&gone).await, Err(Error::Gone(_))));
}

#[tokio::test]
async fn a_taken_port_and_a_failure_halfway() {
    let fake = Fake::new();
    let d = driver(&fake).await;
    let names = d.names("one").unwrap();
    let from = u16::from_str_radix(&hash(&[names.gate.as_bytes()])[..4], 16).unwrap();
    let from = PORTS.start + from % (PORTS.end - PORTS.start);
    fake.world.lock().taken.extend([from, from + 1]);
    // The gate cannot be set up the first time; the box is made, and made whole again.
    fake.fail("exec -T recur-", "Instance is not running");
    assert!(matches!(
        d.create(&spec("one")).await,
        Err(Error::Transient { .. })
    ));
    d.create(&spec("one")).await.unwrap();
    let dial = d.connect("one").await.unwrap();
    assert!(
        dial.address.ends_with(&format!("port={}", from + 2)),
        "{}",
        dial.address
    );
    let w = fake.world.lock();
    assert_eq!(w.instances[&names.gate].up, ["gate"]);
    assert_eq!(w.instances[&names.bx].up, ["box"]);
}

#[tokio::test]
async fn removing_takes_what_recur_made_and_nothing_else() {
    let fake = Fake::new();
    let d = driver(&fake).await;
    d.create(&spec("one")).await.unwrap();
    let other = Incus::with(fake.clone(), "someone-else").unwrap();
    {
        let mut w = fake.world.lock();
        w.networks.insert("incusbr0".into(), Default::default());
    }
    let e = d.remove_all(false).await.unwrap_err();
    assert!(e.to_string().contains("1 sandboxes are there"), "{e}");
    let gone = d.remove_all(true).await.unwrap();
    assert!(
        gone.iter().any(|g| g.starts_with("image recur-box-")),
        "{gone:?}"
    );
    assert!(other.remove_all(false).await.unwrap().is_empty());
    let w = fake.world.lock();
    assert!(w.instances.is_empty() && w.images.is_empty() && w.acls.is_empty());
    assert_eq!(w.networks.keys().collect::<Vec<_>>(), ["incusbr0"]);
}

#[tokio::test]
async fn virtual_machines_where_there_is_kvm() {
    let fake = Fake::new();
    let d = driver(&fake).await;
    let vm = Spec {
        vm: true,
        source: Source::Image(d.image.clone().unwrap()),
        ..spec("one")
    };
    let e = d.create(&vm).await.unwrap_err();
    assert!(e.to_string().contains("KVM support is missing"), "{e}");
    fake.world.lock().kvm = true;
    d.create(&vm).await.unwrap();
    let w = fake.world.lock();
    let bx = &w.instances[&d.names("one").unwrap().bx];
    assert!(bx.vm && bx.image.starts_with("recur-vm-"));
    assert!(!bx.config.contains_key("limits.processes"));
    assert!(!w.instances[&d.names("one").unwrap().gate].vm);
}

#[tokio::test]
async fn a_check_says_what_is_there_and_what_to_do() {
    let fake = Fake::new();
    let d = Incus::with(fake.clone(), "m").unwrap();
    let a = d.check().await.unwrap();
    assert_eq!(
        a.name,
        "Incus 6.0.4 on fake: 60 GB free in the pool default, no virtual machines"
    );
    assert_eq!((a.arch, a.running, a.no_vms), ("amd64", 0, true));
    fake.world.lock().kvm = true;
    let a = d.check().await.unwrap();
    assert!(a.name.ends_with("virtual machines too") && !a.no_vms);

    fake.world.lock().initialized = false;
    let e = d.check().await.unwrap_err().to_string();
    assert!(
        e.contains("has no storage pool") && e.contains("incus admin init --minimal"),
        "{e}"
    );

    fake.fail("query /1.0", "You don't have the needed permissions to talk to the incus daemon (socket path: /var/lib/incus/unix.socket)");
    let e = d.check().await.unwrap_err();
    assert!(matches!(e, Error::Auth(_)), "{e:?}");
    let e = e.to_string();
    assert!(
        e.contains("not in the group incus-admin")
            && e.contains("sudo usermod -aG incus-admin $USER")
            && e.contains("sign in anew"),
        "{e}"
    );
}

#[test]
fn errors_have_a_kind_and_say_what_to_do() {
    for (said, want) in [
        (
            "Error: Failed to fetch instance \"x\" in project \"default\": Instance not found",
            "NotFound",
        ),
        ("Error: Network ACL not found", "NotFound"),
        ("Error: Device doesn't exist", "NotFound"),
        ("Error: Instance is not running", "Transient"),
        ("Error: Failed to write: No space left on device", "Quota"),
        (
            "Error: Get \"http://unix.socket/1.0\": dial unix /var/lib/incus/unix.socket: connect: permission denied",
            "Auth",
        ),
        ("Error: Network \"x\" already exists", "Rejected"),
    ] {
        let e = sort(said, "me@box");
        assert!(format!("{e:?}").starts_with(want), "{said}: {e:?}");
    }
    // Incus's words, then what was found and why, and the command to run.
    for (said, want) in [
        (
            "Error: Failed to run: forklimits ... Failed to start: apparmor_parser failed",
            "cannot start containers, as happens when the server is itself a container without nesting. On its host, allow it with `incus config set <its name> security.nesting=true`",
        ),
        (
            "Error: You don't have the needed permissions to talk to the incus daemon (socket path: /var/lib/incus/unix.socket)",
            "not in the group incus-admin, which gives that. Add it there with `sudo usermod -aG incus-admin $USER`, sign in anew (an ssh connection your config keeps open has the old groups: `ssh -O exit me@box`)",
        ),
        (
            "Error: write: No space left on device",
            "me@box is out of disk space for Incus.",
        ),
    ] {
        let e = sort(said, "me@box").to_string();
        let (words, next) = e.split_once("\n\n").unwrap();
        assert_eq!(words, said);
        assert!(next.contains(want), "{next}");
    }
}

#[test]
fn names_are_short_and_ours() {
    let d = Incus::with(Fake::new(), "0123456789abcdef").unwrap();
    let n = d.names(&"a".repeat(60)).unwrap();
    assert!(n.net.len() <= 15 && n.bx.len() <= 63 && n.gate.len() <= 63);
    assert_ne!(
        n.bx,
        Incus::with(Fake::new(), "other")
            .unwrap()
            .names(&"a".repeat(60))
            .unwrap()
            .bx
    );
    for bad in ["", "-f", "a b", "../x", "A"] {
        assert!(matches!(d.names(bad), Err(Error::NotFound(_))));
    }
    assert!(
        Incus::with(Fake::new(), "x;y").is_err() && Incus::new("-oProxyCommand=x", "m").is_err()
    );
}

#[tokio::test]
async fn a_create_that_broke_off_is_made_whole() {
    let fake = Fake::new();
    let d = driver(&fake).await;
    let gate = d.names("one").unwrap().gate;
    fake.fail(
        &format!("config device add {gate} eth1"),
        "the connection was lost",
    );
    assert!(d.create(&spec("one")).await.is_err());
    assert!(
        !fake
            .world
            .lock()
            .instances
            .contains_key(&d.names("one").unwrap().bx)
    );
    d.create(&spec("one")).await.unwrap();
    assert_eq!(fake.world.lock().instances[&gate].devices.len(), 3);
}
