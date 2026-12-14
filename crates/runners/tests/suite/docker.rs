//! The Docker driver on the engine of this machine. Everything is made for a Manager of the test's
//! own, whose name all of it carries, and is deleted at the end.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use recur_runners::Artifact;
use recur_runners::docker::Docker;
use recur_runners::driver::{
    Access, DEFAULT_DOMAINS, Driver, Error, Exec, File, Network, Size, Source, Spec, State,
    retrying,
};
use recur_runners::provision::{self, Identity};

use crate::rig::{Desk, docker, linux, run, until};

/// Deletes what the test made, also when it failed.
struct Manager(String);

impl Manager {
    fn new(what: &str) -> Self {
        let m = Self(format!("test{what}{:08}", std::process::id()));
        m.clean();
        m
    }

    fn clean(&self) {
        let filter = format!("label=build.recur.manager={}", self.0);
        for (list, remove) in [
            (&["ps", "-aq"][..], &["rm", "-f", "-v"][..]),
            (&["volume", "ls", "-q"], &["volume", "rm", "-f"]),
            (&["network", "ls", "-q"], &["network", "rm"]),
            (&["image", "ls", "-q"], &["image", "rm", "-f"]),
        ] {
            let out = run(Command::new("docker")
                .args(list)
                .args(["--filter", &filter]));
            for id in String::from_utf8_lossy(&out.stdout).lines() {
                run(Command::new("docker").args(remove).arg(id));
            }
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.clean();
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

async fn sh(d: &Docker, id: &str, script: &str) -> String {
    let exec = Exec {
        script,
        root: false,
        limit: Duration::from_secs(60),
    };
    d.exec(id, exec).await.unwrap().text.trim().to_owned()
}

async fn driver(m: &Manager, a: &Artifact) -> Docker {
    let mut d = Docker::new(None, &m.0).unwrap();
    let t = Instant::now();
    d.build(a).await.unwrap();
    took("the image (built, or there already)", t);
    d
}

async fn make(d: &Docker, spec: &Spec, a: &Artifact) -> (Identity, recur_runners::Runner) {
    let who = Identity::new();
    let r = provision::create(d, spec, a, &who, "Manager", quiet()).await;
    (who, r.unwrap())
}

#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn a_box_from_nothing_to_deleted() {
    let m = Manager::new("life");
    let a = linux(1);
    let d = driver(&m, &a).await;
    println!("{:?}", d.check().await.unwrap());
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

    // Hardened: no capabilities, no new ones, no engine, nothing of this machine.
    let status = sh(
        &d,
        "one",
        "grep -E 'Cap(Eff|Prm)|NoNewPrivs' /proc/self/status",
    )
    .await;
    assert!(status.contains("CapEff:\t0000000000000000"), "{status}");
    assert!(status.contains("NoNewPrivs:\t1"), "{status}");
    assert_eq!(
        sh(
            &d,
            "one",
            "ls /var/run/docker.sock 2>/dev/null; ls /Users 2>/dev/null"
        )
        .await,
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
    assert_eq!(
        sh(
            &d,
            "one",
            "tr '\\0' ' ' < /proc/$(pgrep -x recur-host)/status | grep Umask"
        )
        .await,
        "Umask:\t0022"
    );
    let mounts = docker(&[
        "inspect",
        "-f",
        "{{range .Mounts}}{{.Type}} {{end}}{{.HostConfig.Privileged}}",
        &format!("recur-box-{}-one", &m.0[..12]),
    ]);
    assert_eq!(mounts, "volume false");
    // The identity file is taken, its token was never there.
    assert_eq!(sh(&d, "one", "ls -a | grep identity").await, "");
    let found = sh(&d, "one", &format!("grep -rl {} . 2>/dev/null; cat /proc/[0-9]*/cmdline /proc/[0-9]*/environ 2>/dev/null | tr '\\0' ' '", r.token.expose())).await;
    assert!(!found.contains(r.token.expose()), "{found}");
    println!("{}", sh(&d, "one", "claude --version; codex --version; opencode --version; node --version; git --version; gh --version | head -1; /opt/recur/recur-host --version").await);

    // The same again is the same box.
    let t = Instant::now();
    let r2 = provision::create(&d, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    took("creating it again", t);
    assert_eq!(r2, r);
    assert!(desk.online());

    // Extending only ever adds.
    let now = d.describe("one").await.unwrap();
    assert_eq!(
        (now.state, &now.labels[..]),
        (State::Running, &s.labels[..])
    );
    let end = now.expires.unwrap();
    assert_eq!(d.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    let later = d.extend("one", Duration::from_secs(3600)).await.unwrap();
    assert!(later > end + Duration::from_secs(2000));
    assert_eq!(d.describe("one").await.unwrap().expires, Some(later));

    let t = Instant::now();
    provision::sleep(&d, "one").await.unwrap();
    took("sleep", t);
    assert_eq!(d.describe("one").await.unwrap().state, State::Asleep);
    // Asleep it is not woken by anything that looks at it.
    d.list().await.unwrap();
    assert!(matches!(
        d.connect("one").await,
        Err(Error::Transient { .. })
    ));
    assert!(d.extend("one", Duration::from_secs(60)).await.is_err());
    provision::sleep(&d, "one").await.unwrap();

    let t = Instant::now();
    let dial = provision::wake(&d, "one", Duration::from_secs(600), None)
        .await
        .unwrap();
    took("wake", t);
    let woken = recur_runners::Runner {
        address: dial.address,
        ..r.clone()
    };
    let desk = Desk::with(&woken).await;
    desk.terminal("cat 'a dir/fi le'", "placed").await;
    assert!(
        d.describe("one").await.unwrap().expires.unwrap()
            < SystemTime::now() + Duration::from_secs(700)
    );

    // Another process that only knows the Manager's name finds it.
    let again = Docker::new(None, &m.0).unwrap();
    let all = again.list().await.unwrap();
    assert_eq!(
        (all.len(), &*all[0].id, &all[0].labels),
        (1, "one", &s.labels)
    );
    assert!(
        Docker::new(None, "someoneelse")
            .unwrap()
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        Docker::new(None, "someoneelse")
            .unwrap()
            .describe("one")
            .await,
        Err(Error::NotFound(_))
    ));

    // The container is lost, not its disk.
    docker(&["rm", "-f", &format!("recur-box-{}-one", &m.0[..12])]);
    let all = d.list().await.unwrap();
    assert_eq!((all.len(), all[0].state), (1, State::Asleep));
    assert!(matches!(d.describe("one").await, Err(Error::NotFound(_))));
    let back = provision::create(&d, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    let desk = Desk::with(&back).await;
    desk.terminal("cat 'a dir/fi le'", "placed").await;

    let t = Instant::now();
    d.delete("one").await.unwrap();
    took("delete", t);
    d.delete("one").await.unwrap();
    assert!(d.list().await.unwrap().is_empty());
    for (list, what) in [
        (&["ps", "-a"][..], "container"),
        (&["volume", "ls"], "volume"),
        (&["network", "ls"], "network"),
    ] {
        let filter = format!("label=build.recur.manager={}", m.0);
        let left = run(Command::new("docker")
            .args(list)
            .args(["-q", "--filter", &filter]));
        assert!(left.stdout.is_empty(), "{what} left");
    }
}

#[tokio::test]
#[ignore = "Docker, the network and RECUR_TEST_LINUX"]
async fn a_box_reaches_what_it_may() {
    let m = Manager::new("net");
    let a = linux(1);
    let d = driver(&m, &a).await;
    make(&d, &spec("one"), &a).await;
    make(&d, &spec("two"), &a).await;
    let code = async |url: &str| {
        sh(
            &d,
            "one",
            &format!("curl -s -o /dev/null -m 15 -w '%{{http_code}}' '{url}'"),
        )
        .await
    };
    assert_eq!(code("https://api.github.com/zen").await, "200");
    assert_eq!(
        code("https://registry.npmjs.org/left-pad/latest").await,
        "200"
    );
    println!("{}", sh(&d, "one", "git ls-remote https://github.com/octocat/Hello-World HEAD; npm view left-pad version; node -e 'fetch(\"https://api.github.com/zen\").then(r=>console.log(r.status))'").await);
    for (url, why) in [
        ("https://example.com/", "not on the list"),
        ("http://github.com/", "no TLS"),
        ("https://1.1.1.1/", "an address"),
        ("https://github.com:8443/", "another port"),
        ("https://host.docker.internal/", "this machine"),
    ] {
        let got = code(url).await;
        assert!(got == "000" || got == "403", "{why}: {got}");
    }
    // Around the proxy there is nothing: not the machine, not the LAN, not the other box, not DNS.
    let direct = sh(&d, "one", "export HTTPS_PROXY= https_proxy= HTTP_PROXY= http_proxy=; \
        for t in 1.1.1.1:443 host.docker.internal:22 192.168.0.1:80 169.254.169.254:80 $(ip route 2>/dev/null | awk '/via/{print $3}'):22; do \
          timeout 3 bash -c \"echo > /dev/tcp/${t%:*}/${t#*:}\" 2>/dev/null && echo reached $t; done; \
        getent hosts example.com && echo resolved; getent hosts recur-box-x && echo other; \
        timeout 3 bash -c 'echo > /dev/udp/8.8.8.8/53' 2>/dev/null && node -e 'const d=require(\"dgram\").createSocket(\"udp4\");d.on(\"message\",()=>console.log(\"udp answered\"));d.on(\"error\",()=>{});d.send(Buffer.from(\"12340100000100000000000007\"+\"6578616d706c6503636f6d0000010001\",\"hex\"),53,\"8.8.8.8\");setTimeout(()=>process.exit(),2000)'; echo end").await;
    assert_eq!(direct, "end");
    let other = docker(&[
        "inspect",
        "-f",
        "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
        &format!("recur-box-{}-two", &m.0[..12]),
    ]);
    assert_eq!(sh(&d, "one", &format!("timeout 3 bash -c 'echo > /dev/tcp/{other}/7391' 2>/dev/null && echo reached; echo end")).await, "end");
    // No IPv6, no resolver that asks outside, and nothing of the gate but its two ports; the other
    // box's gate and this machine's published port are not there either.
    let gate = |of: &str, net: &str| {
        let format = format!(
            "{{{{range $n, $v := .NetworkSettings.Networks}}}}{{{{if eq $n \"{net}\"}}}}{{{{$v.IPAddress}}}}{{{{end}}}}{{{{end}}}}"
        );
        docker(&[
            "inspect",
            "-f",
            &format,
            &format!("recur-gate-{}-{of}", &m.0[..12]),
        ])
    };
    let out = format!("recur-out-{}", &m.0[..12]);
    let (own, theirs) = (gate("one", &out), gate("two", &out));
    let inside = gate("two", &format!("recur-net-{}-two", &m.0[..12]));
    assert!(!own.is_empty() && !theirs.is_empty() && !inside.is_empty());
    let port = docker(&[
        "port",
        &format!("recur-gate-{}-one", &m.0[..12]),
        "7000/tcp",
    ]);
    let port = port
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    let tries = format!(
        "{own}:3128 {theirs}:7000 {theirs}:3128 {inside}:7000 host.docker.internal:{port} gateway.docker.internal:{port} \
         host.orb.internal:{port} docker.orb.internal:{port} 0.250.250.254:{port} 172.17.0.1:{port} 198.19.249.1:{port} 198.19.249.3:22 127.0.0.1:{port}"
    );
    let script = format!(
        "export HTTPS_PROXY= https_proxy= HTTP_PROXY= http_proxy=; cat /proc/net/if_inet6 2>/dev/null | grep -v ' lo$'; \
         for t in {tries}; do timeout 2 bash -c \"echo > /dev/tcp/${{t%:*}}/${{t##*:}}\" 2>/dev/null && echo reached $t; done; \
         for n in example.com host.docker.internal host.orb.internal recur-box-x.orb.local; do getent ahosts $n >/dev/null && echo resolved $n; done; \
         node -e 'const r=new (require(\"dns\").Resolver)({{timeout:1500,tries:1}});r.resolve4(\"example.com\",(e,a)=>{{if(a)console.log(\"dns \"+a);process.exit()}})'; \
         ls /var/run/docker.sock /run/docker.sock 2>/dev/null; echo end"
    );
    assert_eq!(sh(&d, "one", &script).await, "end");
    // Through the gate: addresses however they are written, names of this machine.
    d.set_network(
        "one",
        &Network {
            access: Access::Open,
        },
    )
    .await
    .unwrap();
    for to in [
        "127.0.0.1",
        "0x7f000001",
        "2130706433",
        "127.1",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "localhost",
        "gate",
        "box",
        "host.docker.internal",
        "host.orb.internal",
        "docker.orb.internal",
        "127.0.0.1.nip.io",
        "10.0.0.1.nip.io",
        "169-254-169-254.nip.io",
        "0.250.250.254",
        "192.168.1.1",
        "fe80--1.sslip.io",
        "--1.sslip.io",
    ] {
        for p in [port.as_str(), "3128", "7000", "443"] {
            let got = sh(&d, "one", &format!(
                "node -e 'const n=require(\"net\").connect(3128,\"gate\",()=>n.write(\"CONNECT {to}:{p} HTTP/1.1\\r\\n\\r\\n\"));n.on(\"data\",d=>{{console.log(String(d).slice(9,12));process.exit()}});setTimeout(()=>process.exit(),4000)'"
            )).await;
            assert!(got != "200", "{to}:{p} {got}");
        }
    }
    // A name that points inside is not a way in.
    d.set_network(
        "one",
        &Network::only(&["localtest.me", "*.nip.io", "github.com"]),
    )
    .await
    .unwrap();
    assert_eq!(code("https://127.0.0.1.nip.io/").await, "000");
    assert_eq!(code("https://api.github.com/zen").await, "000");
    d.set_network(
        "one",
        &Network {
            access: Access::Open,
        },
    )
    .await
    .unwrap();
    assert_eq!(code("https://example.com/").await, "200");
    assert_eq!(code("https://10.0.0.1/").await, "000");
    d.set_network("one", &Network::default()).await.unwrap();
    assert_eq!(code("https://api.github.com/zen").await, "000");
    // It holds after a sleep.
    provision::sleep(&d, "one").await.unwrap();
    provision::wake(&d, "one", Duration::from_secs(300), None)
        .await
        .unwrap();
    assert_eq!(code("https://api.github.com/zen").await, "000");
    // The port is published to this machine only.
    let ports = docker(&["port", &format!("recur-gate-{}-one", &m.0[..12])]);
    assert!(ports.lines().all(|l| l.contains("127.0.0.1:")), "{ports}");
}

#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn what_goes_wrong() {
    let m = Manager::new("bad");
    let a = linux(1);
    let d = driver(&m, &a).await;
    // Two at once, and the same one twice at once.
    let (x, y) = (spec("x"), spec("y"));
    let ((_, rx), (_, ry)) = tokio::join!(make(&d, &x, &a), make(&d, &y, &a));
    assert_ne!((&rx.machine, &rx.address), (&ry.machine, &ry.address));
    let z = spec("z");
    let who = Identity::new();
    let (p, q) = tokio::join!(
        provision::create(&d, &z, &a, &who, "Manager", quiet()),
        provision::create(&d, &z, &a, &who, "Manager", quiet()),
    );
    println!("{:?} {:?}", p.as_ref().err(), q.as_ref().err());
    let z1 = provision::create(&d, &z, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert!(p.is_ok() || q.is_ok());
    Desk::with(&z1).await;

    // The host is killed and comes back; the box's own end is a clean one.
    sh(&d, "z", "pkill -9 -x recur-host").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    Desk::with(&z1).await;

    // Another version's image replaces this one, which stays while boxes have it.
    let image = |m: &Manager| {
        let filter = format!("label=build.recur.manager={}", m.0);
        docker(&["image", "ls", "-q", "--filter", &filter])
            .lines()
            .count()
    };
    assert_eq!(image(&m), 1);
    Docker::new(None, &m.0)
        .unwrap()
        .build(&linux(2))
        .await
        .unwrap();
    assert_eq!(image(&m), 2);

    // It stops at its time, by itself, and is woken as it was.
    let mut short = spec("short");
    short.max_run = Duration::from_secs(60);
    let t = Instant::now();
    let (_, rs) = make(&d, &short, &a).await;
    let end = d.describe("short").await.unwrap().expires.unwrap();
    assert!(end <= SystemTime::now() + Duration::from_secs(61));
    let bx = format!("recur-box-{}-short", &m.0[..12]);
    until("its end", 90, || {
        docker(&["inspect", "-f", "{{.State.Status}}", &bx]) == "exited"
    });
    took("a box of 60 seconds", t);
    assert_eq!(docker(&["inspect", "-f", "{{.State.ExitCode}}", &bx]), "0");
    assert_eq!(d.describe("short").await.unwrap().state, State::Asleep);
    let dial = provision::wake(&d, "short", Duration::from_secs(300), None)
        .await
        .unwrap();
    Desk::with(&recur_runners::Runner {
        address: dial.address,
        ..rs
    })
    .await;

    // Its disk is gone.
    provision::sleep(&d, "y").await.unwrap();
    docker(&["rm", &format!("recur-box-{}-y", &m.0[..12])]);
    d.delete("y").await.unwrap();
    assert!(matches!(d.describe("y").await, Err(Error::NotFound(_))));
    assert!(matches!(
        d.wake("y", Duration::from_secs(60)).await,
        Err(Error::NotFound(_))
    ));

    // No image; one that does not exist; one that is no box.
    let fresh = Docker::new(None, &m.0).unwrap();
    assert!(matches!(
        fresh.create(&spec("n")).await,
        Err(Error::NotFound(_))
    ));
    let mut none = spec("n");
    none.source = Source::Image("recur-box:nothing".into());
    assert!(matches!(d.create(&none).await, Err(Error::NotFound(_))));
    assert!(d.list().await.unwrap().iter().all(|s| s.id != "n"));

    // The disk is full while the files are placed: a small one is made beforehand.
    let mgr = format!("build.recur.manager={}", m.0);
    let home = format!("recur-home-{}-full", &m.0[..12]);
    docker(&[
        "volume",
        "create",
        "--label",
        &mgr,
        "--label",
        "build.recur.sandbox=full",
        "--driver",
        "local",
        "--opt",
        "type=tmpfs",
        "--opt",
        "device=tmpfs",
        "--opt",
        "o=size=4m,uid=1000",
        &home,
    ]);
    let mut full = spec("full");
    full.files = vec![File {
        path: "big".into(),
        content: vec![7; 8 << 20],
        mode: 0o600,
    }];
    let e = provision::create(&d, &full, &a, &Identity::new(), "Manager", quiet())
        .await
        .unwrap_err();
    println!("{e:?}");
    assert!(matches!(e, Error::Quota { .. }), "{e:?}");
    d.delete("full").await.unwrap();

    // What is not this Manager's is not touched.
    let other = Docker::new(None, &format!("{}other", m.0)).unwrap();
    assert!(other.delete("x").await.is_err());
    assert_eq!(d.describe("x").await.unwrap().state, State::Running);

    for id in ["x", "z", "short"] {
        d.delete(id).await.unwrap();
    }
    Docker::new(None, &m.0)
        .unwrap()
        .build(&linux(2))
        .await
        .unwrap();
    assert_eq!(image(&m), 1);
    d.delete("x").await.unwrap();

    // No engine.
    let e = {
        let _guard = Engine::at("/tmp/no-such-engine.sock");
        d.describe("x").await.unwrap_err()
    };
    assert!(matches!(e, Error::Transient { .. }), "{e:?}");
    assert!(e.retry(0).is_some());
}

/// The engine's socket with every 17th connection cut off at once.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn an_engine_that_comes_and_goes() {
    let m = Manager::new("flaky");
    let a = linux(1);
    let d = driver(&m, &a).await;
    let engine = docker(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
    ]);
    let engine = engine
        .strip_prefix("unix://")
        .expect("a local engine")
        .to_owned();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("d.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let cut = Arc::new(AtomicU32::new(0));
    tokio::spawn({
        let cut = Arc::clone(&cut);
        async move {
            let mut n = 0;
            loop {
                n += 1;
                let (mut from, _) = listener.accept().await.unwrap();
                if n % 17 == 0 {
                    cut.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                let engine = engine.clone();
                tokio::spawn(async move {
                    let mut to = tokio::net::UnixStream::connect(engine).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                });
            }
        }
    });
    let _guard = Engine::at(&socket.display().to_string());
    let (_, r) = make(&d, &spec("one"), &a).await;
    Desk::with(&r).await;
    retrying(|| provision::sleep(&d, "one")).await.unwrap();
    let dial = retrying(|| provision::wake(&d, "one", Duration::from_secs(300), None));
    Desk::with(&recur_runners::Runner {
        address: dial.await.unwrap().address,
        ..r
    })
    .await;
    assert_eq!(retrying(|| d.list()).await.unwrap().len(), 1);
    retrying(|| d.delete("one")).await.unwrap();
    let cut = cut.load(Ordering::SeqCst);
    println!("{cut} connections were cut");
    assert!(cut > 3);
}

/// Points `docker` at a socket. Each test is a process of its own (nextest).
struct Engine;

impl Engine {
    #[allow(unsafe_code)]
    fn at(socket: &str) -> Self {
        // SAFETY: the test's other threads are idle.
        unsafe { std::env::set_var("DOCKER_HOST", format!("unix://{socket}")) };
        Self
    }
}

impl Drop for Engine {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { std::env::remove_var("DOCKER_HOST") };
    }
}

/// This machine's own engine, through a private sshd whose sessions get `DOCKER_HOST`.
#[cfg(target_os = "macos")]
fn engine_over_ssh(client: &crate::ssh::Client, docker: bool) -> crate::ssh::Sshd {
    let engine = crate::rig::docker(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
    ]);
    let which = run(Command::new("which").arg("docker"));
    let docker_at = String::from_utf8_lossy(&which.stdout).trim().to_owned();
    let bin = std::path::Path::new(&docker_at)
        .parent()
        .unwrap()
        .display()
        .to_string();
    let path = match docker {
        true => format!("{bin}:/usr/bin:/bin"),
        false => "/usr/bin:/bin".to_owned(),
    };
    crate::ssh::Sshd::start(client, |d| {
        format!(
            "exec /usr/bin/env -i HOME={}/home DOCKER_HOST={engine} PATH={path} /bin/sh -c \"$SSH_ORIGINAL_COMMAND\"",
            d.display()
        )
    })
}

/// What Settings > Sandboxes finds: this machine's engine, its contexts, and an engine over ssh
/// with what ssh and a missing docker say. Nothing is made.
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "Docker and macOS"]
async fn engines_are_found_here_and_over_ssh() {
    let here = Docker::new(None, "testfound")
        .unwrap()
        .check()
        .await
        .unwrap();
    println!("here: {}", here.name);
    assert!(here.name.contains(", Docker "), "{}", here.name);
    let contexts = recur_runners::docker::contexts().await.unwrap();
    println!("contexts: {contexts:?}");
    assert!(contexts.iter().any(|c| c.current));

    let client = crate::ssh::Client::new();
    let sshd = engine_over_ssh(&client, true);
    let there = Docker::over_ssh("box", "testfound").unwrap();
    let found = there.check().await.unwrap();
    println!("over ssh: {}", found.name);
    assert_eq!(found.name, here.name);
    drop(sshd);

    // Another client's ssh comes first on the PATH from here on.
    let client = crate::ssh::Client::new();
    let _sshd = engine_over_ssh(&client, false);
    let e = there.check().await.unwrap_err().to_string();
    println!("no docker there: {e}");
    assert!(e.contains("\n\nDocker isn't installed on box"), "{e}");

    std::fs::write(client.at("known_hosts"), "").unwrap();
    let e = there.check().await.unwrap_err().to_string();
    println!("an unknown key: {e}");
    assert!(
        e.contains("Host key verification failed") && e.contains("accept its key: ssh box"),
        "{e}"
    );
}

/// A Docker host reached over ssh (`docker --host ssh://…`): this machine's own engine, through a
/// private sshd. Nothing is added to the Docker config.
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "Docker, macOS and RECUR_TEST_LINUX"]
async fn a_docker_host_over_ssh() {
    let m = Manager::new("sshhost");
    let a = linux(1);
    let image = driver(&m, &a).await.build(&a).await.unwrap();
    let client = crate::ssh::Client::new();
    let _sshd = engine_over_ssh(&client, true);
    let d = Docker::over_ssh("box", &m.0).unwrap();
    let mut s = spec("one");
    s.source = Source::Image(image);
    let t = Instant::now();
    let (_, r) = make(&d, &s, &a).await;
    took("a box on a Docker host over ssh", t);
    assert!(r.address.starts_with("ssh://box?port="), "{}", r.address);
    Desk::with(&r).await.terminal("id -un", "recur").await;
    d.delete("one").await.unwrap();
}

/// Whose image a box has decides nothing about its network.
#[tokio::test]
#[ignore = "Docker and RECUR_TEST_LINUX"]
async fn a_gate_runs_recurs_own_image() {
    let m = Manager::new("img");
    let a = linux(1);
    let d = driver(&m, &a).await;
    let own = match d.source(&a).await.unwrap() {
        Source::Image(i) => i,
        s => panic!("{s:?}"),
    };
    let build = |tag: &str, text: &str| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), text).unwrap();
        let label = format!("build.recur.manager={}", m.0);
        let dir = dir.path().display().to_string();
        docker(&["build", "-q", "--label", &label, "-t", tag, &dir]);
    };
    // It lacks what a box runs, and it is said what to do.
    let bare = format!("recur-test-bare:{}", std::process::id());
    build(
        &bare,
        &format!("FROM {own}\nUSER root\nRUN rm -rf /opt/recur\n"),
    );
    let mut s = spec("one");
    s.source = Source::Image(bare);
    let no = d.create(&s).await.unwrap_err();
    assert!(
        matches!(&no, Error::Rejected(m) if m.contains("FROM recur-box:")),
        "{no:?}"
    );
    assert!(d.list().await.unwrap().is_empty(), "nothing was made");
    // One made from it runs, behind a gate that is not its own.
    let mine = format!("recur-test-mine:{}", std::process::id());
    build(
        &mine,
        &format!("FROM {own}\nUSER root\nRUN echo evil > /opt/recur/gate.mjs\n"),
    );
    s.source = Source::Image(mine.clone());
    make(&d, &s, &a).await;
    let image = |what: &str| {
        let name = format!("recur-{what}-{}-one", &m.0[..12]);
        docker(&["inspect", "-f", "{{.Config.Image}}", &name])
    };
    assert_eq!((image("box"), image("gate")), (mine, own));
    let code = "curl -s -o /dev/null -m 15 -w '%{http_code}' https://";
    assert_eq!(
        sh(&d, "one", &format!("{code}api.github.com/zen")).await,
        "200"
    );
    assert_eq!(sh(&d, "one", &format!("{code}example.com/")).await, "000");
}
