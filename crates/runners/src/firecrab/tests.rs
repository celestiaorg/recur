//! Against the Firecrab of [`super::fake`], and the scripts that reach a real one, run here.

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
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), format!("{f} 1.0.0")).unwrap();
    }
    Artifact::local(dir.path(), "1.0.0", 1).unwrap()
}

async fn driver(fake: &Arc<Fake>, a: &Artifact) -> Firecrab {
    let mut d = Firecrab::with(fake.clone(), "Manager-1").unwrap();
    d.build(a).await.unwrap();
    d
}

async fn sh(d: &Firecrab, id: &str, script: &str, root: bool) -> Output {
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
    let d = driver(&fake, &a).await;
    let image = d.image.clone().unwrap();
    assert!(
        image.starts_with("127.0.0.1-") && image.contains("-recur-"),
        "{image}"
    );
    assert_eq!(
        fake.count("POST /api/oci/import"),
        2,
        "debian:13, then Recur's"
    );
    // Built once; the build VM is gone, and its network stays for the next build.
    let vms = fake.count("POST /api/vms");
    driver(&fake, &a).await;
    assert_eq!(fake.count("POST /api/oci/import"), 2);
    assert_eq!(fake.count("POST /api/vms"), vms, "no second build");
    assert!(
        !fake
            .world
            .lock()
            .vms
            .values()
            .any(|v| str_of(&v["name"]).ends_with("-build"))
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
    let n = d.names("one").unwrap();
    let bx = fake.by_name(&n.bx).unwrap();
    let gate = fake.by_name(&n.gate).unwrap();
    assert_eq!(
        (bx["cpu"].as_u64(), bx["ram"].as_u64()),
        (Some(3), Some(4096))
    );
    assert_eq!(bx["env"]["RECUR_SANDBOX"], "one");
    assert_eq!(
        bx["env"]["HTTPS_PROXY"],
        format!("http://{}:3128", str_of(&gate["ipv4"]))
    );
    assert_eq!(
        (gate["template"].as_str(), gate["ram"].as_u64()),
        (Some(&*image), Some(256))
    );
    assert_eq!(bx["diskGb"], 32);
    assert_eq!(fake.up(&n.bx), ["box"]);
    assert_eq!(fake.up(&n.gate), ["gate"]);
    let port = bx["portForwards"][0]["hostPort"].as_u64().unwrap();
    assert!(PORTS.contains(&(port as u16)));

    // The same again is the same box, and nothing is made twice.
    let posts = fake.count("POST /api/vms");
    assert_eq!(d.create(&s).await.unwrap().state, State::Running);
    assert_eq!(fake.count("POST /api/vms"), posts);
    assert_eq!(d.list().await.unwrap().len(), 1);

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
    assert_eq!(
        sh(&d, "one", "cat 'a dir/fi le'", false).await.text,
        "placed"
    );
    let big = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(big.path(), vec![7u8; 100_000]).unwrap();
    d.upload("one", big.path(), "/tmp/big").await.unwrap();
    assert_eq!(
        sh(&d, "one", "wc -c < /tmp/big", false).await.text.trim(),
        "100000"
    );

    let later = d.extend("one", Duration::from_secs(3600)).await.unwrap();
    assert!(later > end);
    // Earlier is no change.
    assert_eq!(
        d.extend("one", Duration::from_secs(60)).await.unwrap(),
        later
    );
    assert_eq!(
        d.connect("one").await.unwrap().address,
        format!("ssh://me@fake?port={port}")
    );
    d.set_network("one", &Network::only(&["example.com"]))
        .await
        .unwrap();
    let rule = sh(&d, "one", "true", true).await;
    assert_eq!(rule.code, 0);

    d.sleep("one").await.unwrap();
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    assert!(matches!(
        d.connect("one").await,
        Err(Error::Transient { .. })
    ));
    let woke = d.wake("one", Duration::from_secs(300)).await.unwrap();
    assert_eq!(woke.state, State::Running);
    assert_eq!(fake.up(&n.bx), ["box"]);

    d.delete("one").await.unwrap();
    {
        let w = fake.world.lock();
        assert!(
            !w.vms
                .values()
                .any(|v| v["name"] == *n.bx || v["name"] == *n.gate)
        );
        assert!(
            !w.groups
                .values()
                .any(|g| g["name"] == *n.bx || g["name"] == *n.gate)
        );
        assert!(!w.networks.values().any(|g| g["name"] == *n.net));
    }
    assert!(matches!(d.describe("one").await, Err(Error::NotFound(_))));
    d.delete("one").await.unwrap();
    assert!(matches!(d.snapshot("one").await, Err(Error::Rejected(_))));
}

#[tokio::test]
async fn boxes_are_apart_and_only_this_managers() {
    let (fake, a) = (Fake::new(), artifact());
    let d = driver(&fake, &a).await;
    d.create(&spec("one")).await.unwrap();
    d.create(&spec("two")).await.unwrap();
    let (one, two) = (d.names("one").unwrap(), d.names("two").unwrap());
    let (b1, b2) = (
        fake.by_name(&one.bx).unwrap(),
        fake.by_name(&two.bx).unwrap(),
    );
    assert_ne!(b1["microNetworkId"], b2["microNetworkId"]);
    assert_ne!(
        b1["portForwards"][0]["hostPort"],
        b2["portForwards"][0]["hostPort"]
    );

    let other = Firecrab::with(fake.clone(), "manager-2").unwrap();
    assert!(other.list().await.unwrap().is_empty());
    assert!(matches!(
        other.describe("one").await,
        Err(Error::NotFound(_))
    ));
    assert_eq!(d.list().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_network_that_overlaps_takes_the_next() {
    let (fake, a) = (Fake::new(), artifact());
    let d = driver(&fake, &a).await;
    let mut e = serde_json::json!({ "error": { "code": "validation_failed", "message": "request validation failed" } });
    e["error"]["fields"] =
        serde_json::json!({ "subnetCidr": "overlaps lab, which is already in use" });
    fake.fail("POST /api/micro-networks", 400, e);
    d.create(&spec("one")).await.unwrap();
}

#[test]
fn a_gate_reaches_public_addresses_only() {
    let p = public();
    assert_eq!(p.len(), 73);
    assert_eq!((&*p[0], &*p[72]), ("1.0.0.0/8", "208.0.0.0/4"));
    for (b, l) in BLOCKED {
        let net = std::net::Ipv4Addr::from(b).to_string();
        assert!(
            !p.iter().any(|c| c.starts_with(&format!("{net}/"))),
            "{net}/{l}"
        );
    }
    // With the gate's ingress, within Firecrab's 256 rules of a group.
    assert!(p.len() * 2 < 256);
}

#[tokio::test]
async fn what_is_wrong_in_plain_words() {
    let (fake, a) = (Fake::new(), artifact());
    let d = driver(&fake, &a).await;

    let ok = d.check().await.unwrap();
    assert_eq!(
        ok.name,
        "Firecrab 0.4.4 (Firecracker 1.18.0) on me@fake, Ubuntu 24.04.5 LTS: 686 GB free"
    );
    assert_eq!(ok.arch, "arm64");

    fake.world.lock().kvm = false;
    let Err(Error::Rejected(m)) = d.create(&spec("one")).await else {
        panic!("started without KVM")
    };
    assert!(
        m.contains(
            "did not start: startingProcess: the VM shim exited before it accepted a connection\n\n"
        ) && m.contains("/dev/kvm"),
        "{m}"
    );

    fake.world.lock().version = "0.3.1".into();
    let Err(Error::Rejected(m)) = d.check().await else {
        panic!()
    };
    assert!(
        m.starts_with("Firecrab 0.3.1 runs on me@fake.\n\nRecur needs 0.4.4"),
        "{m}"
    );

    fake.world.lock().api_down = true;
    let Err(Error::Transient { message, .. }) = d.check().await else {
        panic!()
    };
    assert!(
        message.contains("does not answer at 127.0.0.1:5523"),
        "{message}"
    );

    let e = sort(
        429,
        r#"{"error":{"code":"rate_limited","message":"Docker Hub anonymous pull quota exhausted"}}"#,
        "srv",
    );
    assert!(
        matches!(&e, Error::Quota { message, .. } if message.contains("Docker Hub login")),
        "{e:?}"
    );
    let e = sort(
        400,
        r#"{"error":{"code":"validation_failed","message":"request validation failed","fields":{"ram":"must be a power of two"}}}"#,
        "srv",
    );
    assert_eq!(
        e,
        Error::Rejected(
            "request validation failed: ram must be a power of two (validation_failed)".into()
        )
    );
    assert!(matches!(
        sort(
            409,
            r#"{"error":{"code":"import_in_progress","message":"busy"}}"#,
            "srv"
        ),
        Error::Transient { .. }
    ));
}

#[tokio::test]
async fn a_failed_build_says_so_and_leaves_no_vm() {
    let (fake, a) = (Fake::new(), artifact());
    let mut d = Firecrab::with(fake.clone(), "manager-1").unwrap();
    fake.fail("POST /api/vms", 400, serde_json::json!({ "error": { "code": "validation_failed", "message": "request validation failed", "fields": { "diskGb": "below the image minimum" } } }));
    let Err(Error::Rejected(m)) = d.build(&a).await else {
        panic!()
    };
    assert_eq!(
        m,
        "request validation failed: diskGb below the image minimum (validation_failed)"
    );
    assert!(
        !fake
            .world
            .lock()
            .vms
            .values()
            .any(|v| str_of(&v["name"]).ends_with("-build"))
    );
}

/// An API on a port here that answers what `answer` says for a path.
async fn stub(answer: fn(&str) -> (u16, String)) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let mut buf = Vec::new();
            let mut chunk = vec![0; 65536];
            let req = loop {
                let n = c.read(&mut chunk).await.unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                let req = String::from_utf8_lossy(&buf).into_owned();
                let Some((head, body)) = req.split_once("\r\n\r\n") else {
                    if n == 0 { break req } else { continue }
                };
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if body.len() >= len || n == 0 {
                    break req;
                }
            };
            let line = req.lines().next().unwrap_or_default().to_owned();
            let (code, body) = answer(&line);
            let body = format!("{body}{}", req.split("\r\n\r\n").nth(1).unwrap_or_default());
            let r = format!(
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = c.write_all(r.as_bytes()).await;
        }
    });
    port
}

/// A shell here whose `curl` goes to `port` and whose `ssh` runs its command here.
fn here(port: u16, dir: &Path) -> Shell {
    let real = std::process::Command::new("/bin/sh")
        .args(["-c", "command -v curl"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    std::fs::write(
        dir.join("curl"),
        format!("#!/bin/sh\nfor a; do shift; set -- \"$@\" \"$(printf %s \"$a\" | sed 's/:5523/:{port}/')\"; done\nexec {} \"$@\"\n", real.trim()),
    )
    .unwrap();
    // Checks what a real ssh is given, then runs the command.
    std::fs::write(
        dir.join("ssh"),
        "#!/bin/sh\nk=; h=\nwhile [ $# -gt 2 ]; do case \"$1\" in -i) k=$2; shift;; -o) case \"$2\" in UserKnownHostsFile=*) h=${2#*=};; esac; shift;; esac; shift; done\n\
         [ \"$(cat \"$k\")\" = KEY ] && [ \"$(cat \"$h\")\" = '10.224.0.3 ssh-ed25519 AAAAhost' ] && [ \"$1\" = root@10.224.0.3 ] || { echo bad ssh >&2; exit 255; }\nexec /bin/sh -c \"$2\"\n",
    )
    .unwrap();
    for f in ["curl", "ssh"] {
        std::process::Command::new("chmod")
            .args(["+x"])
            .arg(dir.join(f))
            .status()
            .unwrap();
    }
    Shell(How::Here(vec![
        "/usr/bin/env".into(),
        format!("PATH={}:/usr/bin:/bin", dir.display()),
        "/bin/sh".into(),
        "-c".into(),
    ]))
}

#[tokio::test]
async fn the_scripts_that_reach_firecrab() {
    let port = stub(|line| match line {
        l if l.starts_with("GET /api/vms/v1/ssh-key ") => (200, "KEY".into()),
        l if l.starts_with("GET /api/vms/v1/ssh-host-key ") => (
            200,
            r#"{"fingerprint":"SHA256:x","publicKey":"ssh-ed25519 AAAAhost"}"#.into(),
        ),
        l if l.starts_with("POST /api/vms ") => (201, String::new()),
        _ => (
            404,
            r#"{"error":{"code":"not_found","message":"resource not found"}}"#.into(),
        ),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let s = here(port, dir.path());

    let (code, body) = s
        .api("POST", "/api/vms", Some(r#"{"name":"it's"}"#))
        .await
        .unwrap();
    assert_eq!(
        (code, &*body),
        (201, r#"{"name":"it's"}"#),
        "the body is sent whole"
    );
    let (code, body) = s.api("GET", "/api/nope", None).await.unwrap();
    assert_eq!(code, 404);
    assert!(body.contains("not_found"));

    let ran = s
        .vm(
            "v1",
            "10.224.0.3",
            "echo \"$(id -u) $(pwd)\"; cat; echo e >&2; exit 4",
            true,
            Then::Bytes(b"in\n"),
            LIMIT,
        )
        .await
        .unwrap();
    assert_eq!(ran.code, 4);
    // The fake ssh runs here, where /root is no home.
    assert!(ran.out.ends_with("in\ne\n"), "{ran:?}");
    let Err(Error::Transient { message, .. }) = s
        .vm("v2", "10.224.0.3", "true", true, Then::Bytes(b""), LIMIT)
        .await
    else {
        panic!()
    };
    assert!(
        message.contains("Firecrab gave no key for the VM v2"),
        "{message}"
    );

    let down = here(1, dir.path());
    let Err(Error::Transient { message, .. }) = down.api("GET", "/api/info", None).await else {
        panic!()
    };
    assert!(
        message.contains("Firecrab's API does not answer at 127.0.0.1:5523 on this computer"),
        "{message}"
    );
}
