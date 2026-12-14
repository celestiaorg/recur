//! Against the server of [`super::fake`].

use parking_lot::Mutex;

use super::fake::{Fake, Fault, TOKEN, now};
use super::*;
use crate::artifact::Artifact;
use crate::driver::{DEFAULT_DOMAINS, retrying};
use crate::provision::{self, Identity};

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 3,
            memory_mb: 6144,
        },
        vm: false,
        max_run: Duration::from_secs(600),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("RECUR_SANDBOX_IDLE".into(), "300".into())],
        files: vec![File {
            path: "/home/sprite/x y".into(),
            content: b"placed".to_vec(),
            mode: 0o600,
        }],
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

const ONE: &str = "recur-mgr1-one";

#[tokio::test]
async fn a_sprite_from_nothing_to_deleted() {
    let fake = Fake::start().await;
    let s = fake.driver();
    let (sp, a, who) = (spec("one"), artifact(), Identity::new());
    let r = provision::create(&s, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    // Reached on this machine's loopback, through the API.
    assert!(r.address.starts_with("ws://127.0.0.1:"), "{}", r.address);
    {
        let st = fake.state.lock();
        let b = &st.sprites[ONE];
        assert_eq!(b.memory, Some(6144));
        assert_eq!(b.files["/home/sprite/x y"], b"placed");
        assert_eq!(b.modes["/home/sprite/x y"], "0600");
        assert!(b.labels.contains(&"workspace:w1".to_owned()));
        assert!(
            b.env.contains("export RECUR_SANDBOX_IDLE='300'"),
            "{}",
            b.env
        );
        let rules = b.rules["rules"].as_array().unwrap();
        assert!(rules.contains(&json!({ "domain": "github.com", "action": "allow" })));
        assert_eq!(
            rules.last(),
            Some(&json!({ "domain": "*", "action": "deny" }))
        );
        assert_eq!((b.keeper, b.started), ("running", true));
        assert!(b.until > now() + 500);
        let token = r.token.expose();
        assert!(
            !b.files
                .values()
                .any(|f| String::from_utf8_lossy(f).contains(token))
        );
    }
    // Again: no second sprite, and nothing installed again.
    let execs = fake.count("GET /v1/sprites/recur-mgr1-one/exec");
    provision::create(&s, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    let made = fake
        .state
        .lock()
        .log
        .iter()
        .filter(|l| *l == "POST /v1/sprites")
        .count();
    assert_eq!(made, 1);
    assert!(fake.count("GET /v1/sprites/recur-mgr1-one/exec") - execs < 8);

    let d = s.describe("one").await.unwrap();
    assert_eq!((d.state, &d.labels[..]), (State::Running, &sp.labels[..]));
    // An end moves later only.
    let end = fake.state.lock().sprites[ONE].until;
    let said = s.extend("one", Duration::from_secs(60)).await.unwrap();
    assert_eq!(said, SystemTime::UNIX_EPOCH + Duration::from_secs(end));
    let later = s.extend("one", Duration::from_secs(1800)).await.unwrap();
    assert!(later > SystemTime::UNIX_EPOCH + Duration::from_secs(end + 1100));

    // Sleeping stops the keeper and waits until it pauses; nothing keeps it awake then.
    provision::sleep(&s, "one").await.unwrap();
    assert_eq!(s.describe("one").await.unwrap().state, State::Asleep);
    {
        let st = fake.state.lock();
        let b = &st.sprites[ONE];
        assert_eq!((b.keeper, b.until, b.started), ("stopped", 0, false));
    }
    provision::sleep(&s, "one").await.unwrap();
    // Looking wakes nothing.
    let looked = s.list().await.unwrap();
    assert_eq!((looked.len(), looked[0].state), (1, State::Asleep));
    assert!(s.connect("one").await.is_err());
    assert_eq!(fake.state.lock().sprites[ONE].wakes, 0);

    // A wake starts the keeper again for its time, and the host.
    provision::wake(&s, "one", Duration::from_secs(900), None)
        .await
        .unwrap();
    {
        let st = fake.state.lock();
        let b = &st.sprites[ONE];
        assert_eq!((b.keeper, b.started, b.wakes), ("running", true, 1));
        assert!(b.until > now() + 800 && b.until <= now() + 900);
    }

    s.delete("one").await.unwrap();
    s.delete("one").await.unwrap();
    assert!(fake.state.lock().sprites.is_empty());
}

#[tokio::test]
async fn a_host_that_is_done_lets_it_pause() {
    let fake = Fake::start().await;
    let s = fake.driver();
    provision::create(
        &s,
        &spec("one"),
        &artifact(),
        &Identity::new(),
        "M",
        quiet(),
    )
    .await
    .unwrap();
    // The host ended itself, idle: nothing holds the sprite.
    fake.one(|b| b.started = false);
    let mut state = State::Running;
    for _ in 0..100 {
        state = s.describe("one").await.unwrap().state;
        if state == State::Asleep {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(state, State::Asleep);
    // Its end came while it worked.
    provision::wake(&s, "one", Duration::from_secs(60), None)
        .await
        .unwrap();
    fake.one(|b| b.until = now() - 1);
    for _ in 0..100 {
        state = s.describe("one").await.unwrap().state;
        if state == State::Asleep {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(state, State::Asleep);
}

#[tokio::test]
async fn sleeping_ends_commands_that_still_run() {
    let fake = Fake::start().await;
    let s = fake.driver();
    s.create(&spec("one")).await.unwrap();
    fake.one(|b| b.busy = true);
    s.sleep("one").await.unwrap();
    assert_eq!(
        fake.count("POST /v1/sprites/recur-mgr1-one/exec/17/kill"),
        1
    );
    assert_eq!(s.describe("one").await.unwrap().state, State::Asleep);
}

#[tokio::test]
async fn failures_duplicates_and_delays() {
    let fake = Fake::start().await;
    let s = fake.driver();
    let (sp, a, who) = (spec("one"), artifact(), Identity::new());
    // The answer to the first create is lost; the second finds it made.
    fake.fault("POST /v1/sprites", Fault::After);
    fake.fault(
        "GET /v1/sprites/recur-mgr1-one",
        Fault::Status(
            503,
            r#"{"error":"busy","message":"try later","sprite_id":"x","retry_after_seconds":1}"#,
            None,
        ),
    );
    fake.fault("POST /policy/network", Fault::After);
    fake.fault("GET /v1/sprites/recur-mgr1-one/exec", Fault::Before);
    fake.fault(
        "PUT /services/recur-keeper",
        Fault::Late(Duration::from_millis(300)),
    );
    fake.fault("PUT /fs/write", Fault::Before);
    fake.fault("PUT /fs/write", Fault::After);
    fake.fault(
        "GET /v1/sprites/recur-mgr1-one/exec",
        Fault::Status(
            429,
            r#"{"error":"rate_limited","message":"slow down"}"#,
            Some("1"),
        ),
    );
    provision::create(&s, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    let left: Vec<&str> = fake.state.lock().faults.iter().map(|f| f.0).collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(fake.state.lock().sprites.len(), 1);

    // Two at once are one sprite.
    let t = spec("two");
    let (x, y) = tokio::join!(s.create(&t), s.create(&t));
    assert!(x.is_ok() && y.is_ok(), "{x:?} {y:?}");
    assert_eq!(fake.state.lock().sprites.len(), 2);

    // A crash between making a sprite and recording it: the list finds it by its labels.
    let again = fake.driver();
    let ids: Vec<String> = again
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|x| x.id)
        .collect();
    assert_eq!(ids, ["one", "two"]);

    // What a command says comes whole, both streams.
    let out = s
        .exec(
            "one",
            Exec {
                script: "two streams",
                root: false,
                limit: Duration::from_secs(5),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        Output {
            code: 3,
            text: "outerr".into()
        }
    );
    // Deleting whose answer was lost, and once more.
    fake.fault("DELETE /v1/sprites/recur-mgr1-two", Fault::After);
    retrying(|| s.delete("two")).await.unwrap();
    s.delete("two").await.unwrap();
    assert_eq!(fake.state.lock().sprites.len(), 1);
}

#[tokio::test]
async fn errors_have_a_kind_plain_words_and_no_token() {
    let fake = Fake::start().await;
    let s = fake.driver();
    s.create(&spec("one")).await.unwrap();
    for (code, body, retry, want, again, says) in [
        (
            401,
            r#"{"error":"unauthorized","message":"Invalid or expired token"}"#,
            None,
            "Auth",
            false,
            "Invalid or expired token (401)",
        ),
        (
            402,
            r#"{"type":"about:blank","title":"Payment required","status":402,"detail":"Add a payment method to keep using Sprites","code":"payment_required","retryable":false,"error":"payment_required","message":"Add a payment method","resolve_url":"https://sprites.dev/billing"}"#,
            None,
            "Quota",
            false,
            "Add a payment method to keep using Sprites (402)",
        ),
        (
            403,
            r#"{"error":"forbidden"}"#,
            None,
            "Auth",
            false,
            "forbidden (403)",
        ),
        (
            403,
            r#"{"type":"about:blank","title":"Limit","status":403,"detail":"Your plan allows 3 sprites","code":"sprite_limit","retryable":false,"error":"sprite_limit","message":"limit"}"#,
            None,
            "Quota",
            false,
            "Your plan allows 3 sprites (403)",
        ),
        (
            404,
            r#"{"error":"not found"}"#,
            None,
            "NotFound",
            false,
            "not found (404)",
        ),
        (
            410,
            "session ended",
            None,
            "Gone",
            false,
            "session ended (410)",
        ),
        (
            429,
            r#"{"error":"concurrent_sprite_limit_exceeded","message":"3 of 3 sprites run at once","current_count":3,"limit":3,"upgrade_available":true,"upgrade_message":"","upgrade_url":"https://sprites.dev/upgrade"}"#,
            None,
            "Quota",
            false,
            "3 of 3 sprites run at once (429)",
        ),
        (
            429,
            r#"{"error":"sprite_creation_rate_limited","message":"too fast","limit":10,"window_seconds":60,"retry_after_seconds":7,"tier":"free"}"#,
            None,
            "Quota",
            true,
            "too fast (429)",
        ),
        (
            429,
            r#"{"error":"rate_limited"}"#,
            Some("3"),
            "Quota",
            true,
            "rate_limited (429)",
        ),
        (
            500,
            r#"{"error":"internal"}"#,
            None,
            "Transient",
            true,
            "internal (500)",
        ),
        (
            503,
            r#"{"error":"start_failed","message":"no capacity","sprite_id":"x","retry_after_seconds":2}"#,
            None,
            "Transient",
            true,
            "no capacity (503)",
        ),
        (
            400,
            r#"{"error":{"code":"bad","message":"bad name","details":{},"request_id":null}}"#,
            None,
            "Rejected",
            false,
            "bad name (400)",
        ),
    ] {
        fake.fault("GET /v1/sprites", Fault::Status(code, body, retry));
        let e = s.describe("one").await.unwrap_err();
        assert!(format!("{e:?}").starts_with(want), "{code}: {e:?}");
        assert_eq!(e.retry(0).is_some(), again, "{code} {body}");
        let text = e.to_string();
        assert_eq!(text.split("\n\n").next(), Some(says));
        // What a person has to act on says why, and what to do.
        let acts = matches!(e, Error::Auth(_)) || (matches!(e, Error::Quota { .. }) && !again);
        assert_eq!(text.contains("\n\n"), acts, "{text}");
        match code {
            402 => assert!(
                text.contains("Fix it at https://sprites.dev/billing"),
                "{text}"
            ),
            429 if acts => assert!(
                text.contains("`sprite list`") && text.contains("at https://sprites.dev/upgrade"),
                "{text}"
            ),
            401 => assert!(text.contains("sprites.dev/account"), "{text}"),
            _ => {}
        }
        assert!(!format!("{e:?}{e}").contains(TOKEN));
    }
    fake.fault("GET /v1/sprites", Fault::Before);
    let e = s.describe("one").await.unwrap_err();
    assert!(matches!(e, Error::Transient { .. }) && !format!("{e:?}").contains(TOKEN));
    assert!(
        e.to_string().contains("`curl -sI https://api.sprites.dev`"),
        "{e}"
    );
    let wrong = fake.driver_of("other", "mgr1");
    assert!(matches!(wrong.check().await, Err(Error::Auth(_))));
    for bad in ["", "..", "a/b", "a?x=1", "A"] {
        assert!(
            matches!(s.describe(bad).await, Err(Error::NotFound(_))),
            "{bad}"
        );
    }
    // What a sprite cannot do is said, not tried.
    let mut sp = spec("three");
    sp.source = Source::Image("ubuntu".into());
    assert!(matches!(s.create(&sp).await, Err(Error::Rejected(_))));
    assert!(matches!(s.snapshot("one").await, Err(Error::Rejected(_))));
    s.delete_snapshot("anything").await.unwrap();
}

#[tokio::test]
async fn only_this_managers_sprites_are_seen_and_touched() {
    let fake = Fake::start().await;
    let s = fake.driver();
    for i in 0..5 {
        s.create(&spec(&format!("b{i}"))).await.unwrap();
    }
    let other = fake.driver_of(TOKEN, "mgr2");
    other.create(&spec("theirs")).await.unwrap();
    let ids: Vec<String> = s.list().await.unwrap().into_iter().map(|x| x.id).collect();
    assert_eq!(ids, ["b0", "b1", "b2", "b3", "b4"]);
    fake.state.lock().running_limit = Some(10);
    let account = s.check().await.unwrap();
    assert_eq!((account.running, account.max_running), (5, Some(10)));
    assert_eq!(account.name, "Sprites organization my-org");
    assert!(account.prices.iter().any(|p| p.what.contains("CPU")));
    assert!(account.prices.iter().any(|p| p.what.contains("Memory")));
    // One of that name which someone else labelled.
    fake.state
        .lock()
        .sprites
        .get_mut("recur-mgr1-b0")
        .unwrap()
        .labels
        .clear();
    for e in [
        s.describe("b0").await.map(|_| ()),
        s.delete("b0").await,
        s.create(&spec("b0")).await.map(|_| ()),
    ] {
        assert!(matches!(e, Err(Error::Rejected(_))), "{e:?}");
    }
}

#[tokio::test]
async fn a_rule_is_the_apis_and_changes_at_once() {
    let fake = Fake::start().await;
    let s = fake.driver();
    s.create(&spec("one")).await.unwrap();
    let rule = |access| rules(&Network { access });
    let deny = json!({ "domain": "*", "action": "deny" });
    assert_eq!(rule(Access::Open), json!({ "rules": [] }));
    assert_eq!(rule(Access::Closed), json!({ "rules": [deny] }));
    assert_eq!(
        rule(Access::Only(vec![
            "github.com".into(),
            "*.npmjs.org".into()
        ])),
        json!({ "rules": [
            { "domain": "github.com", "action": "allow" },
            { "domain": "*.npmjs.org", "action": "allow" },
            deny,
        ]})
    );
    let closed = Network::default();
    s.set_network("one", &closed).await.unwrap();
    assert_eq!(fake.state.lock().sprites[ONE].rules, rule(Access::Closed));
}

#[tokio::test]
async fn the_live_check_finds_this_server_as_assumed_and_leaves_nothing() {
    let fake = Fake::start().await;
    let s = fake.driver();
    let (sp, a, who) = (spec("mine"), artifact(), Identity::new());
    provision::create(&s, &sp, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    let found = Mutex::new(Vec::new());
    live::check(&s, &|f| found.lock().push(f)).await;
    let found = found.into_inner();
    let off: Vec<_> = found
        .iter()
        .filter(|f| f.as_assumed != Some(true) && f.what != "Cost")
        .collect();
    assert!(off.is_empty(), "{off:#?}");
    assert!(found.len() > 14, "{found:#?}");
    let st = fake.state.lock();
    let left: Vec<&String> = st.sprites.keys().collect();
    assert_eq!(left, ["recur-mgr1-mine"], "its own sprite, and no other");
}

#[tokio::test]
async fn the_live_check_says_what_differs() {
    let fake = Fake::start().await;
    let found = Mutex::new(Vec::new());
    fake.fault(
        "POST /v1/sprites",
        Fault::Status(402, r#"{"type":"t","title":"Payment required","status":402,"detail":"Add a card","code":"c","retryable":false,"error":"e","message":"m"}"#, None),
    );
    live::check(&fake.driver(), &|f| found.lock().push(f)).await;
    let ended = found.lock().iter().any(|f| f.what == "Test stopped early");
    assert!(ended, "{:#?}", found.lock());
    found.lock().clear();
    live::check(&fake.driver_of("wrong", "mgr1"), &|f| found.lock().push(f)).await;
    let last = found.lock().last().cloned().unwrap();
    assert_eq!(
        (last.what.as_str(), last.as_assumed),
        ("Token works", Some(false))
    );
}

#[test]
fn what_is_paid_for_is_what_a_sprite_is_given() {
    let g = given(Size {
        cpus: 2,
        memory_mb: 4096,
    });
    assert_eq!((g.cpus, g.memory_mb), (8, 4096));
}
