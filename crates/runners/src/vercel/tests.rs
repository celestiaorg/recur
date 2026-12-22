//! Against the server of [`super::fake`].

use std::time::Duration;

use parking_lot::Mutex;

use super::fake::{Fake, Fault, TOKEN, check_policy};
use super::*;
use crate::artifact::Artifact;
use crate::driver::{DEFAULT_DOMAINS, Size, retrying};
use crate::provision::{self, Identity};

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        source: Source::Default,
        size: Size {
            cpus: 3,
            memory_mb: 9000,
        },
        vm: false,
        max_run: Duration::from_secs(600),
        region: Some("fra1".into()),
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("A".into(), "b".into())],
        files: vec![File {
            path: "/vercel/x y".into(),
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

#[tokio::test]
async fn a_box_from_nothing_to_deleted() {
    let fake = Fake::start().await;
    let v = fake.driver();
    let (s, a, who) = (spec("one"), artifact(), Identity::new());
    let r = provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert_eq!(r.address, fake.base.replace("http", "ws"));
    {
        let st = fake.state.lock();
        let b = &st.boxes["recur-mgr1-one"];
        assert_eq!(b.body["resources"], json!({ "vcpus": 6, "memory": 12288 }));
        assert_eq!(b.body["image"], IMAGE);
        assert_eq!(b.body["region"], "fra1");
        assert_eq!(b.body["snapshotExpiration"], 0);
        assert_eq!(b.files["/vercel/x y"], b"placed");
        assert!(b.body["networkPolicy"]["allow"]["github.com"].is_array());
        // Neither token nor hash is in what was asked for.
        assert!(!b.body.to_string().contains(r.token.expose()));
    }
    // Again: no second box, and nothing is installed again.
    let uploads = fake.count("POST /v2/sandboxes/sessions");
    provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert_eq!(fake.count("POST /v4/sandboxes"), 1);
    assert!(fake.count("POST /v2/sandboxes/sessions") - uploads < 8);
    // Another version of the host goes into it while agents may work there.
    fake.state
        .lock()
        .boxes
        .get_mut("recur-mgr1-one")
        .unwrap()
        .installed = false;
    provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert!(fake.state.lock().boxes["recur-mgr1-one"].installed);

    let d = v.describe("one").await.unwrap();
    assert_eq!(
        (d.state, &d.labels[..]),
        (crate::driver::State::Running, &s.labels[..])
    );
    let end = d.expires.unwrap();
    assert_eq!(v.extend("one", Duration::from_secs(60)).await.unwrap(), end);
    let later = v.extend("one", Duration::from_secs(1800)).await.unwrap();
    assert!(later > end + Duration::from_secs(1100));
    // Past the plan, which is not repeated.
    let e = v
        .extend("one", Duration::from_secs(7200))
        .await
        .unwrap_err();
    assert!(
        matches!(e, Error::Quota { .. }) && e.retry(0).is_none(),
        "{e:?}"
    );

    provision::sleep(&v, "one").await.unwrap();
    assert_eq!(
        v.describe("one").await.unwrap().state,
        crate::driver::State::Asleep
    );
    provision::sleep(&v, "one").await.unwrap();
    // Looking wakes nothing.
    let looked = v.list().await.unwrap();
    assert_eq!(
        (looked.len(), looked[0].state),
        (1, crate::driver::State::Asleep)
    );
    assert!(v.connect("one").await.is_err());
    assert_eq!(fake.state.lock().boxes["recur-mgr1-one"].sessions, 1);

    // A wake is another session, and the host is started again.
    provision::wake(&v, "one", Duration::from_secs(900), None)
        .await
        .unwrap();
    {
        let st = fake.state.lock();
        let b = &st.boxes["recur-mgr1-one"];
        assert_eq!(
            (b.sessions, b.started, &b.body["timeout"]),
            (2, true, &json!(900_000))
        );
    }
    provision::wake(&v, "one", Duration::from_secs(900), None)
        .await
        .unwrap();
    assert_eq!(fake.state.lock().boxes["recur-mgr1-one"].sessions, 2);

    v.delete("one").await.unwrap();
    v.delete("one").await.unwrap();
    let st = fake.state.lock();
    assert!(st.boxes.is_empty() && st.snapshots.is_empty());
}

#[tokio::test]
async fn a_snapshot_has_no_identity_and_outlives_its_box() {
    let fake = Fake::start().await;
    let v = fake.driver();
    let a = artifact();
    let id = provision::prepare(&v, &spec("base"), &a, None, quiet())
        .await
        .unwrap();
    {
        let st = fake.state.lock();
        assert!(st.boxes.is_empty() && st.snapshots[&id] == "manual");
    }
    let s = provision::from_snapshot(&spec("two"), &id);
    let who = Identity::new();
    provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    // Only its files were written: the host was there.
    assert_eq!(fake.state.lock().boxes["recur-mgr1-two"].files.len(), 1);
    provision::sleep(&v, "two").await.unwrap();
    v.delete("two").await.unwrap();
    assert!(fake.state.lock().snapshots.contains_key(&id));
    v.delete_snapshot(&id).await.unwrap();
    v.delete_snapshot(&id).await.unwrap();
    let e = provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Gone(_)), "{e:?}");
}

#[tokio::test]
async fn failures_duplicates_and_delays() {
    let fake = Fake::start().await;
    let v = fake.driver();
    let (s, a, who) = (spec("one"), artifact(), Identity::new());
    // The answer to the first create is lost; the second finds it made. Every kind of failure
    // in between is got over.
    fake.fault("POST /v4/sandboxes", Fault::After);
    fake.fault(
        "GET /v2/sandboxes/recur-mgr1-one",
        Fault::Status(503, "x", None),
    );
    fake.fault("POST /cmd", Fault::Status(422, "sandbox_stopping", None));
    fake.fault("POST /cmd", Fault::Before);
    fake.fault("POST /network-policy", Fault::After);
    fake.fault("POST /fs/write", Fault::Before);
    fake.fault("POST /fs/write", Fault::After);
    fake.fault("POST /cmd", Fault::Late(Duration::from_millis(300)));
    fake.fault("POST /cmd", Fault::Status(429, "rate_limited", Some("1")));
    provision::create(&v, &s, &a, &who, "Manager", quiet())
        .await
        .unwrap();
    assert!(fake.state.lock().faults.is_empty());
    assert_eq!(fake.state.lock().boxes.len(), 1);

    // Two at once are one box.
    let t = spec("two");
    let (x, y) = tokio::join!(v.create(&t), v.create(&t));
    assert!(x.is_ok() && y.is_ok(), "{x:?} {y:?}");
    assert_eq!(fake.state.lock().boxes.len(), 2);

    // Stopped twice, with the first answer lost.
    fake.fault("POST /stop", Fault::After);
    v.sleep("two").await.unwrap();
    // A wake while it stops waits; its session is another.
    fake.state.lock().stop("recur-mgr1-one");
    provision::wake(&v, "one", Duration::from_secs(300), None)
        .await
        .unwrap();

    // Its time comes while nobody looks.
    fake.state
        .lock()
        .boxes
        .get_mut("recur-mgr1-one")
        .unwrap()
        .until = 1;
    assert!(matches!(
        v.exec(
            "one",
            Exec {
                script: "x",
                root: false,
                limit: Duration::from_secs(1)
            }
        )
        .await,
        Err(Error::Transient { .. })
    ));
    retrying(|| v.wake("one", Duration::from_secs(300)))
        .await
        .unwrap();

    // Its snapshot is gone: so is the box.
    v.sleep("two").await.unwrap();
    fake.state.lock().snapshots.clear();
    let e = v.wake("two", Duration::from_secs(60)).await.unwrap_err();
    assert!(matches!(e, Error::Gone(_)), "{e:?}");

    // A stream that breaks off is asked for its end; what a command says comes whole.
    let out = v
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
}

#[tokio::test]
async fn errors_have_a_kind_and_no_token() {
    let fake = Fake::start().await;
    let v = fake.driver();
    v.create(&spec("one")).await.unwrap();
    for (code, name, retry, want, again) in [
        (401, "x", None, "Auth", false),
        (403, "forbidden", None, "Auth", false),
        (402, "x", None, "Quota", false),
        (404, "x", None, "NotFound", false),
        (410, "snapshot_not_found", None, "Gone", false),
        (410, "sandbox_stopped", None, "Transient", true),
        (422, "sandbox_snapshotting", None, "Transient", true),
        (422, "x", None, "Rejected", false),
        (400, "x", None, "Rejected", false),
        (429, "x", Some("7"), "Quota", true),
        (429, "x", None, "Quota", false),
        (500, "x", None, "Transient", true),
        (504, "x", None, "Transient", true),
    ] {
        fake.fault("GET /v2", Fault::Status(code, name, retry));
        let e = v.describe("one").await.unwrap_err();
        assert!(format!("{e:?}").starts_with(want), "{code} {name}: {e:?}");
        assert_eq!(e.retry(0).is_some(), again, "{code} {name}");
        assert!(!format!("{e:?}{e}").contains(TOKEN));
    }
    fake.fault("GET /v2", Fault::Before);
    let e = v.describe("one").await.unwrap_err();
    assert!(matches!(e, Error::Transient { .. }) && !format!("{e:?}").contains(TOKEN));
    let mut wrong = fake.driver();
    wrong.token = Secret::new("other");
    assert!(matches!(wrong.check().await, Err(Error::Auth(_))));
    for bad in ["", "..", "a/b", "a?resume=true", "A"] {
        assert!(
            matches!(v.describe(bad).await, Err(Error::NotFound(_))),
            "{bad}"
        );
    }
    assert!(matches!(
        v.delete_snapshot("../one").await,
        Err(Error::Transient { .. })
    ));
}

#[tokio::test]
async fn only_this_managers_boxes_are_seen_and_touched() {
    let fake = Fake::start().await;
    let v = fake.driver();
    for i in 0..5 {
        v.create(&spec(&format!("b{i}"))).await.unwrap();
    }
    let mut other = fake.driver();
    other.manager = "mgr2".into();
    other.create(&spec("theirs")).await.unwrap();
    let ids: Vec<String> = v.list().await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["b0", "b1", "b2", "b3", "b4"]);
    assert_eq!(v.check().await.unwrap().running, 5);
    // One of that name which someone else tagged.
    fake.state
        .lock()
        .boxes
        .get_mut("recur-mgr1-b0")
        .unwrap()
        .body["tags"] = json!({});
    for e in [
        v.describe("b0").await.map(|_| ()),
        v.delete("b0").await,
        v.create(&spec("b0")).await.map(|_| ()),
    ] {
        assert!(matches!(e, Err(Error::Rejected(_))), "{e:?}");
    }
}

#[test]
fn a_rule_is_the_apis() {
    let with = |access| policy(&Network { access });
    assert_eq!(with(Access::Closed), json!({ "mode": "deny-all" }));
    assert_eq!(with(Access::Only(vec![])), json!({ "mode": "deny-all" }));
    assert_eq!(with(Access::Open), json!({ "mode": "allow-all" }));
    let only = with(Access::Only(vec!["github.com".into()]));
    assert_eq!(only, json!({ "allow": { "github.com": [] } }));
    check_policy(&only);
}

#[tokio::test]
async fn the_live_check_finds_this_server_as_assumed_and_leaves_nothing() {
    let fake = Fake::start().await;
    let v = fake.driver();
    let (s, a, who) = (spec("mine"), artifact(), Identity::new());
    let made = provision::create(&v, &s, &a, &who, "Manager", quiet()).await;
    made.unwrap();
    let found = Mutex::new(Vec::new());
    live::check(&v, &|f| found.lock().push(f)).await;
    let found = found.into_inner();
    let off: Vec<_> = found
        .iter()
        .filter(|f| f.as_assumed != Some(true) && f.what != "Cost")
        .collect();
    assert!(off.is_empty(), "{off:#?}");
    assert!(found.len() > 12, "{found:#?}");
    assert_eq!(found[0].as_assumed, None);
    let st = fake.state.lock();
    let left: Vec<&String> = st.boxes.keys().collect();
    assert_eq!(left, ["recur-mgr1-mine"], "its own box, and no other");
    assert!(
        st.log
            .iter()
            .all(|l| !l.contains("mine") || !l.starts_with("DELETE"))
    );
}

#[tokio::test]
async fn the_live_check_says_what_differs() {
    let fake = Fake::start().await;
    let found = Mutex::new(Vec::new());
    fake.fault(
        "POST /v4/sandboxes",
        Fault::Status(402, "payment_required", None),
    );
    live::check(&fake.driver(), &|f| found.lock().push(f)).await;
    let ended = found.lock().iter().any(|f| f.what == "Test stopped early");
    assert!(ended, "{:#?}", found.lock());
    found.lock().clear();
    live::check(&fake.driver_of("wrong", "mgr1"), &|f| found.lock().push(f)).await;
    let last = found.lock().last().cloned().unwrap();
    assert_eq!(
        (last.what.as_str(), last.as_assumed),
        ("Token, team and project work", Some(false))
    );
}

/// A snapshot costs until somebody deletes it, and nothing else would name this one.
#[tokio::test]
async fn a_deletion_whose_answer_is_lost_leaves_no_snapshot() {
    let fake = Fake::start().await;
    let v = fake.driver();
    v.create(&spec("one")).await.unwrap();
    v.sleep("one").await.unwrap();
    assert_eq!(fake.state.lock().snapshots.len(), 1);
    fake.fault("DELETE /v2/sandboxes/recur-mgr1-one", Fault::After);
    retrying(|| v.delete("one")).await.unwrap();
    assert!(fake.state.lock().boxes.is_empty());
    assert!(fake.state.lock().snapshots.is_empty());
    // And once more finds nothing, as before.
    v.delete("one").await.unwrap();
}

#[test]
fn what_is_paid_for_is_what_a_box_is_given() {
    let given = |cpus, memory_mb| {
        let s = super::given(Size { cpus, memory_mb });
        (s.cpus, s.memory_mb)
    };
    assert_eq!(given(1, 512), (1, 2048));
    assert_eq!(given(1, 8192), (4, 8192));
    assert_eq!(given(3, 4096), (4, 8192));
}
