//! Against the server of [`super::fake`].

use parking_lot::Mutex;

use super::fake::{Fake, Fault, KEY, now};
use super::*;
use crate::artifact::Artifact;
use crate::driver::{DEFAULT_DOMAINS, retrying};
use crate::provision::{self, Identity};

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 2,
            memory_mb: 4096,
        },
        vm: false,
        max_run: Duration::from_secs(600),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("RECUR_SANDBOX_IDLE".into(), "300".into())],
        files: Vec::new(),
        labels: vec![("workspace".into(), "w1".into())],
    }
}

fn artifact() -> Artifact {
    let dir = tempfile::tempdir().unwrap();
    for f in ["recur-host", "recur-cli"] {
        std::fs::write(dir.path().join(f), f).unwrap();
    }
    Artifact::local(dir.path(), "1.0.0", 1).unwrap()
}

fn quiet() -> &'static (dyn Fn(&str) + Send + Sync) {
    &|_| {}
}

fn sh(script: &str) -> Exec<'_> {
    Exec {
        script,
        root: false,
        limit: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn a_sandbox_from_nothing_to_deleted() {
    let fake = Fake::start().await;
    let e = fake.driver();
    let (sp, a, who) = (spec("one"), artifact(), Identity::new());
    let r = provision::create(&e, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    // Reached on this machine's loopback, which adds the traffic token.
    assert!(r.address.starts_with("ws://127.0.0.1:"), "{}", r.address);
    {
        let st = fake.state.lock();
        let t = st
            .templates
            .values()
            .find(|t| t.names[0].starts_with("recur-box-"))
            .unwrap();
        assert_eq!((t.cpus, t.memory_mb, t.status), (2, 4096, "ready"));
        assert!(t.from.starts_with("node:24"), "{}", t.from);
        assert!(
            t.steps.to_string().contains("@anthropic-ai/claude-code@2."),
            "{}",
            t.steps
        );
        let b = st.sandboxes.values().next().unwrap();
        assert_eq!(b.template, t.id);
        assert_eq!(b.metadata["workspace"], "w1");
        assert_eq!(b.metadata[MANAGER], "mgr1");
        assert_eq!(b.env["RECUR_SANDBOX_IDLE"], "300");
        assert!(
            b.network["allowOut"]
                .as_array()
                .unwrap()
                .contains(&json!("github.com"))
        );
        assert_eq!(b.network["denyOut"], json!([ALL]));
        assert!(!b.public && b.installed && b.started);
        assert_eq!(b.modes[".recur-identity"], 0o600);
        let token = r.token.expose();
        assert!(
            !b.files
                .values()
                .any(|f| String::from_utf8_lossy(f).contains(token))
        );
        assert!(b.until > now() + 500_000);
    }
    // Again: no second sandbox or template, and nothing installed again.
    let builds = fake.count("POST /v3/templates");
    provision::create(&e, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert_eq!(fake.exactly("POST /v2/sandboxes"), 1);
    assert_eq!((builds, fake.count("POST /v3/templates")), (1, 1));
    // The host once, and the identity each time.
    assert_eq!(fake.count("POST /files"), 3);

    let d = e.describe("one").await.unwrap();
    assert_eq!((d.state, &d.labels[..]), (State::Running, &sp.labels[..]));
    // An end moves later only.
    let end = d.expires.unwrap();
    assert_eq!(e.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    let later = e.extend("one", Duration::from_secs(1800)).await.unwrap();
    assert!(later > end + Duration::from_secs(1100));
    assert!(e.describe("one").await.unwrap().expires.unwrap() > end + Duration::from_secs(1100));

    // Sleeping ends the host and pauses it; looking wakes nothing.
    provision::sleep(&e, "one").await.unwrap();
    provision::sleep(&e, "one").await.unwrap();
    let looked = e.list().await.unwrap();
    assert_eq!((looked.len(), looked[0].state), (1, State::Asleep));
    assert!(e.connect("one").await.is_err());
    assert!(matches!(
        e.exec("one", sh("id -un")).await,
        Err(Error::Transient { .. })
    ));
    fake.one(|b| assert_eq!((b.pauses, b.resumes, b.started), (1, 0, false)));

    // A wake resumes it for its time, and starts the host.
    provision::wake(&e, "one", Duration::from_secs(900), None)
        .await
        .unwrap();
    fake.one(|b| {
        assert_eq!((b.state, b.resumes, b.started), ("running", 1, true));
        assert!(b.until > now() + 800_000 && b.until <= now() + 900_000);
    });

    e.delete("one").await.unwrap();
    e.delete("one").await.unwrap();
    assert!(
        fake.state.lock().sandboxes.is_empty(),
        "{:#?}",
        fake.state.lock().log
    );
    assert!(matches!(e.describe("one").await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn a_box_made_again_after_its_delete_is_new() {
    let fake = Fake::start().await;
    let e = fake.driver();
    e.create(&spec("one")).await.unwrap();
    let first = e.snapshot("one").await.unwrap();
    assert_ne!(e.snapshot("one").await.unwrap(), first);
    e.delete("one").await.unwrap();
    e.create(&spec("one")).await.unwrap();
    assert_eq!(e.describe("one").await.unwrap().state, State::Running);
    assert_eq!(fake.state.lock().sandboxes.len(), 1);
}

#[tokio::test]
async fn a_list_behind_by_a_moment_is_not_believed() {
    let fake = Fake::start().await;
    fake.state.lock().list_lag = 3;
    let e = fake.driver();
    for _ in 0..2 {
        e.create(&spec("lag")).await.unwrap();
        assert_eq!(e.describe("lag").await.unwrap().state, State::Running);
        e.exec("lag", sh("echo hi")).await.unwrap();
        e.delete("lag").await.unwrap();
        assert!(matches!(e.describe("lag").await, Err(Error::NotFound(_))));
    }
    assert!(fake.state.lock().sandboxes.is_empty());
}

#[tokio::test]
async fn a_process_that_runs_is_there_after_a_pause() {
    let fake = Fake::start().await;
    let e = fake.driver();
    e.create(&spec("one")).await.unwrap();
    e.exec("one", sh("setsid sleep 600 </dev/null >/dev/null 2>&1 &"))
        .await
        .unwrap();
    e.sleep("one").await.unwrap();
    e.wake("one", Duration::from_secs(60)).await.unwrap();
    let runs = e.exec("one", sh("pgrep -x sleep")).await.unwrap();
    assert_eq!(runs.code, 0);
    // One whose agent did not answer at its pause starts from its disk alone.
    e.sleep("one").await.unwrap();
    fake.one(|b| b.unresponsive = true);
    e.wake("one", Duration::from_secs(60)).await.unwrap();
    fake.one(|b| assert_eq!((b.state, b.cold), ("running", 1)));
    assert_eq!(e.exec("one", sh("pgrep -x sleep")).await.unwrap().code, 1);
}

#[tokio::test]
async fn at_its_end_it_pauses_by_itself() {
    let fake = Fake::start().await;
    let e = fake.driver();
    e.create(&spec("one")).await.unwrap();
    fake.one(|b| b.until = now() - 1);
    assert_eq!(e.describe("one").await.unwrap().state, State::Asleep);
    fake.one(|b| assert_eq!(b.pauses, 1));
    // A sleep then has nothing to do.
    e.sleep("one").await.unwrap();
    let paused = fake
        .state
        .lock()
        .log
        .iter()
        .filter(|l| l.ends_with("/pause"))
        .count();
    assert_eq!(paused, 0);
}

#[tokio::test]
async fn a_template_that_still_builds_is_waited_for() {
    let fake = Fake::start().await;
    fake.state.lock().build_polls = 5;
    let e = fake.driver();
    // Two at once: one build, and both wait for it.
    let (a, b) = (spec("a"), spec("b"));
    let (x, y) = tokio::join!(e.create(&a), e.create(&b));
    assert!(x.is_ok() && y.is_ok(), "{x:?} {y:?}");
    assert_eq!(fake.state.lock().sandboxes.len(), 2);
    assert!(fake.count("POST /v3/templates") <= 2);
    // Another size is another template.
    let mut c = spec("c");
    c.size.memory_mb = 8192;
    e.create(&c).await.unwrap();
    let names: Vec<String> = fake
        .state
        .lock()
        .templates
        .values()
        .map(|t| t.names[0].clone())
        .collect();
    assert!(names.iter().any(|n| n.ends_with("-2c8192m")), "{names:?}");

    // A build that fails says why, and the next try builds again.
    let fake = Fake::start().await;
    let e = fake.driver();
    fake.fault("POST /v2/templates/", Fault::Build("2"));
    let err = e.create(&spec("a")).await.unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    assert!(
        text.contains("libjavascriptcoregtk") && text.contains("(step 2)"),
        "{text}"
    );
    assert!(
        text.contains("\n\nTry again") && text.contains("e2b.dev/dashboard"),
        "{text}"
    );
    e.create(&spec("a")).await.unwrap();
    assert_eq!(fake.count("POST /v3/templates"), 2);
}

#[tokio::test]
async fn failures_duplicates_and_delays() {
    let fake = Fake::start().await;
    let e = fake.driver();
    let (sp, a, who) = (spec("one"), artifact(), Identity::new());
    // The answer to the first create is lost; the second is the same call, and makes nothing.
    fake.fault("POST /v2/sandboxes", Fault::After);
    fake.fault(
        "GET /v2/sandboxes",
        Fault::Status(
            503,
            r#"{"code":503,"message":"service unavailable"}"#,
            Some("1"),
        ),
    );
    fake.fault("POST /process.Process/Start", Fault::Before);
    fake.fault("POST /files", Fault::After);
    fake.fault("PUT /sandboxes/", Fault::Late(Duration::from_millis(300)));
    fake.fault(
        "GET /v2/sandboxes",
        Fault::Status(
            429,
            r#"{"code":429,"message":"rate limit exceeded"}"#,
            Some("1"),
        ),
    );
    provision::create(&e, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    let left: Vec<&str> = fake.state.lock().faults.iter().map(|f| f.0).collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(fake.state.lock().sandboxes.len(), 1);

    // A second sandbox of the same box, as a server that keeps no idempotency keys makes when a
    // list misses the first: one is kept.
    let mut two = spec("two");
    two.source = Source::Image("base".into());
    e.create(&two).await.unwrap();
    fake.state.lock().idempotent = false;
    fake.fault("GET /v2/sandboxes", Fault::Status(200, "[]", None));
    // As another process would, which did not make it.
    made().remove(&e.made_key("two"));
    e.create(&two).await.unwrap();
    assert_eq!(fake.exactly("POST /v2/sandboxes"), 3);
    assert_eq!(fake.state.lock().sandboxes.len(), 2);
    assert_eq!(fake.count("DELETE /sandboxes/"), 1);

    // A crash between making a sandbox and recording it: the list finds it by its metadata.
    let again = fake.driver();
    let ids: Vec<String> = again
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|x| x.id)
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"one".into()) && ids.contains(&"two".into()));

    // What a command says comes whole, both streams.
    let out = e.exec("one", sh("two streams")).await.unwrap();
    assert_eq!(
        out,
        Output {
            code: 3,
            text: "outerr".into()
        }
    );
    // Deleting whose answer was lost, and once more.
    fake.fault("DELETE /sandboxes/", Fault::After);
    retrying(|| e.delete("two")).await.unwrap();
    e.delete("two").await.unwrap();
    assert_eq!(fake.state.lock().sandboxes.len(), 1);
}

#[tokio::test]
async fn errors_have_a_kind_plain_words_and_no_key() {
    let fake = Fake::start().await;
    let e = fake.driver();
    e.create(&spec("one")).await.unwrap();
    for (code, body, retry, want, again, says) in [
        (
            401,
            r#"{"code":401,"message":"Invalid API key"}"#,
            None,
            "Auth",
            false,
            "Invalid API key (401)",
        ),
        (
            403,
            r#"{"code":403,"message":"team is blocked"}"#,
            None,
            "Quota",
            false,
            "team is blocked (403)",
        ),
        (
            404,
            r#"{"code":404,"message":"not found"}"#,
            None,
            "NotFound",
            false,
            "not found (404)",
        ),
        (
            429,
            r#"{"code":429,"message":"You have reached the maximum number of concurrent E2B sandboxes (20)"}"#,
            None,
            "Quota",
            false,
            "You have reached the maximum number of concurrent E2B sandboxes (20) (429)",
        ),
        (
            429,
            r#"{"code":429,"message":"rate limit exceeded"}"#,
            Some("3"),
            "Quota",
            true,
            "rate limit exceeded (429)",
        ),
        (
            500,
            r#"{"code":500,"message":"internal"}"#,
            None,
            "Transient",
            true,
            "internal (500)",
        ),
        (
            503,
            r#"{"code":503,"message":"no capacity","error_code":"sandbox_capacity_unavailable"}"#,
            None,
            "Transient",
            true,
            "no capacity (503)",
        ),
        (
            500,
            r#"{"code":500,"message":"vcpu count out of bounds","error_code":"sandbox_create_refused"}"#,
            None,
            "Rejected",
            false,
            "vcpu count out of bounds (500)",
        ),
        (
            400,
            r#"{"code":400,"message":"bad metadata"}"#,
            None,
            "Rejected",
            false,
            "bad metadata (400)",
        ),
        (
            502,
            "<html>bad gateway</html>",
            None,
            "Transient",
            true,
            "<html>bad gateway</html> (502)",
        ),
    ] {
        fake.fault("GET /v2/sandboxes", Fault::Status(code, body, retry));
        let err = e.describe("one").await.unwrap_err();
        assert!(format!("{err:?}").starts_with(want), "{code}: {err:?}");
        assert_eq!(err.retry(0).is_some(), again, "{code} {body}");
        let text = err.to_string();
        assert_eq!(text.split("\n\n").next(), Some(says));
        // What a person has to act on says why, and what to do.
        let acts = matches!(err, Error::Auth(_)) || (matches!(err, Error::Quota { .. }) && !again);
        assert_eq!(text.contains("\n\n"), acts, "{text}");
        if acts {
            assert!(text.contains("e2b.dev/dashboard"), "{text}");
        }
        assert!(!format!("{err:?}{err}").contains(KEY));
    }
    fake.fault("GET /v2/sandboxes", Fault::Before);
    let err = e.describe("one").await.unwrap_err();
    assert!(matches!(err, Error::Transient { .. }) && !format!("{err:?}").contains(KEY));
    let curl = format!("`curl -sI {}/health`", fake.base);
    assert!(err.to_string().contains(&curl), "{err}");
    let wrong = fake.driver_of("other", "mgr1");
    let err = wrong.check().await.unwrap_err();
    assert!(
        matches!(err, Error::Auth(_)) && err.to_string().contains("API Keys"),
        "{err}"
    );
    for bad in ["", "..", "a/b", "a?x=1", "A"] {
        assert!(
            matches!(e.describe(bad).await, Err(Error::NotFound(_))),
            "{bad}"
        );
    }
    // A run longer than the plan allows says so.
    fake.state.lock().cap = 3600;
    let mut long = spec("long");
    long.max_run = Duration::from_secs(7200);
    let err = e.create(&long).await.unwrap_err();
    assert!(matches!(err, Error::Quota { .. }), "{err:?}");
    assert!(err.to_string().contains("an hour on Hobby"), "{err}");
    // Its end is the plan's, whatever was asked for.
    let end = e.extend("one", Duration::from_secs(7200)).await.unwrap();
    assert!(end < SystemTime::now() + Duration::from_secs(3601));
    // What E2B cannot do is said, not tried.
    let mut sp = spec("three");
    sp.source = Source::Image("no/such template".into());
    assert!(matches!(e.create(&sp).await, Err(Error::Rejected(_))));
}

#[tokio::test]
async fn only_this_managers_sandboxes_are_seen_and_touched() {
    let fake = Fake::start().await;
    let e = fake.driver();
    for i in 0..5 {
        e.create(&spec(&format!("b{i}"))).await.unwrap();
    }
    let other = fake.driver_of(KEY, "mgr2");
    other.create(&spec("theirs")).await.unwrap();
    let mut ids: Vec<String> = e.list().await.unwrap().into_iter().map(|x| x.id).collect();
    ids.sort();
    assert_eq!(ids, ["b0", "b1", "b2", "b3", "b4"]);
    let account = e.check().await.unwrap();
    assert_eq!((account.running, account.max_running), (5, None));
    assert_eq!(account.name, "E2B team for this API key");
    assert!(account.prices.iter().any(|p| p.what.contains("CPU")));
    assert!(account.prices.iter().any(|p| p.what.contains("Memory")));
    // Another Manager's is not this one's, by any name.
    assert!(matches!(
        e.describe("theirs").await,
        Err(Error::NotFound(_))
    ));
    e.delete("theirs").await.unwrap();
    assert_eq!(other.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_rule_is_the_apis() {
    let fake = Fake::start().await;
    let e = fake.driver();
    let rule = |access| network(&Network { access });
    assert_eq!(rule(Access::Open), json!({}));
    assert_eq!(rule(Access::Closed), json!({ "denyOut": [ALL] }));
    assert_eq!(rule(Access::Only(Vec::new())), json!({ "denyOut": [ALL] }));
    assert_eq!(
        rule(Access::Only(vec![
            "github.com".into(),
            "*.npmjs.org".into()
        ])),
        json!({ "allowOut": ["github.com", "*.npmjs.org"], "denyOut": [ALL] })
    );

    // At once.
    e.create(&spec("one")).await.unwrap();
    e.set_network("one", &Network::only(&["github.com"]))
        .await
        .unwrap();
    fake.one(|b| {
        assert_eq!(
            b.network,
            json!({ "allowOut": ["github.com"], "denyOut": [ALL] })
        )
    });
    let refused = e
        .exec("one", sh("curl -sS -m 20 https://example.com/"))
        .await
        .unwrap();
    assert_eq!(refused.code, 7);
    e.set_network("one", &Network::default()).await.unwrap();
    fake.one(|b| assert_eq!(b.network, json!({ "denyOut": [ALL] })));
}

#[tokio::test]
async fn a_prepared_project_is_a_snapshot_of_its_disk() {
    let fake = Fake::start().await;
    let e = fake.driver();
    let snap = provision::prepare(&e, &spec("prep"), &artifact(), None, quiet())
        .await
        .unwrap();
    assert!(
        snap.starts_with("snap") && snap.ends_with(":default"),
        "{snap}"
    );
    assert!(
        fake.state.lock().sandboxes.is_empty(),
        "the box it was made in is deleted"
    );
    // A box of it has the host, and is not installed again.
    let from = provision::from_snapshot(&spec("one"), &snap);
    let r = provision::create(&e, &from, &artifact(), &Identity::new(), "M", quiet()).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(fake.count("POST /v3/templates"), 1);
    // The host once, into the snapshot; the identity into the box.
    assert_eq!(fake.count("POST /files"), 2);
    e.delete_snapshot(&snap).await.unwrap();
    e.delete_snapshot(&snap).await.unwrap();
    let err = e
        .create(&provision::from_snapshot(&spec("two"), &snap))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[tokio::test]
async fn the_live_check_finds_this_server_as_assumed_and_leaves_nothing() {
    let fake = Fake::start().await;
    let e = fake.driver();
    provision::create(
        &e,
        &spec("mine"),
        &artifact(),
        &Identity::new(),
        "M",
        quiet(),
    )
    .await
    .unwrap();
    let found = Mutex::new(Vec::new());
    live::check(&e, &|f| found.lock().push(f)).await;
    let found = found.into_inner();
    let off: Vec<_> = found
        .iter()
        .filter(|f| f.as_assumed != Some(true) && f.what != "Cost")
        .collect();
    assert!(off.is_empty(), "{off:#?}");
    assert!(found.len() > 18, "{found:#?}");
    let st = fake.state.lock();
    let left: Vec<&Value> = st
        .sandboxes
        .values()
        .map(|b| &b.metadata[SANDBOX])
        .collect();
    assert_eq!(left, [&json!("mine")], "its own sandbox, and no other");
}

#[tokio::test]
async fn the_live_check_says_what_differs() {
    let fake = Fake::start().await;
    let found = Mutex::new(Vec::new());
    fake.fault(
        "POST /v3/templates",
        Fault::Status(
            403,
            r#"{"code":403,"message":"templates are not available on this plan"}"#,
            None,
        ),
    );
    live::check(&fake.driver(), &|f| found.lock().push(f)).await;
    let ended = found.lock().iter().any(|f| f.what == "Test stopped early");
    assert!(ended, "{:#?}", found.lock());
    found.lock().clear();
    live::check(&fake.driver_of("wrong", "mgr1"), &|f| found.lock().push(f)).await;
    let last = found.lock().last().cloned().unwrap();
    assert_eq!(
        (last.what.as_str(), last.as_assumed),
        ("API key works", Some(false))
    );
}

#[test]
fn a_server_is_e2bs_own_a_domain_or_an_api() {
    assert_eq!(api_of("").unwrap(), API);
    assert_eq!(
        api_of(" e2b.example.com/ ").unwrap(),
        "https://api.e2b.example.com"
    );
    assert_eq!(
        api_of("https://e2b.internal:8443").unwrap(),
        "https://e2b.internal:8443"
    );
    assert_eq!(
        api_of("http://127.0.0.1:3000").unwrap(),
        "http://127.0.0.1:3000"
    );
    for bad in [
        "http://e2b.example.com",
        "https://u:p@x.y",
        "https://x.y/?a=1",
        "ftp://x.y",
        "a b",
    ] {
        let err = api_of(bad).unwrap_err();
        assert!(
            matches!(err, Error::Rejected(_)) && err.to_string().contains("https://"),
            "{bad}"
        );
    }
    let own = E2b::new(Secret::new("k"), "", "m").unwrap();
    let theirs = E2b::new(Secret::new("k"), "e2b.example.com", "m").unwrap();
    let d = json!({});
    assert_eq!(own.port_url("i1", &d, 7391), "https://7391-i1.e2b.app");
    assert_eq!(
        theirs.port_url("i1", &d, 49983),
        "https://49983-i1.e2b.example.com"
    );
    let d = json!({ "domain": "eu.e2b.dev" });
    assert_eq!(own.port_url("i1", &d, 7391), "https://7391-i1.eu.e2b.dev");
}

#[test]
fn the_template_is_the_dockerfiles() {
    let (from, steps) = recipe();
    assert!(from.starts_with("node:") && !from.contains(' '), "{from}");
    let text = steps.to_string();
    for arg in ["CLAUDE_CODE", "CODEX", "OPENCODE"] {
        let v = DOCKERFILE
            .lines()
            .find_map(|l| l.strip_prefix(&format!("ARG {arg}=")))
            .unwrap();
        assert!(text.contains(&format!("@{v}")), "{arg}");
    }
    assert!(!text.contains("@latest"));
    let mise = DOCKERFILE.lines().find_map(|l| l.strip_prefix("ARG MISE="));
    assert!(text.contains(&format!("MISE={} ", mise.unwrap())));
}
