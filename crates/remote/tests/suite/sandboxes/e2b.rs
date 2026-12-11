//! The E2B driver through a Manager: its API and `envd` as a fake server, real engines in the
//! sandboxes, reached through a loopback port that adds their traffic tokens.

use std::sync::Arc;

use recur_remote::Drivers;
use recur_runners::Artifact;
use recur_runners::driver::{self, Driver};
use recur_runners::e2b::fake::{Fake, Fault, Hosts, KEY, now};
use recur_services::api::{SandboxAction, SandboxKind, SandboxProvider, SandboxState};

use super::cloud::{Cloud, Maker};
use super::{World, until};

struct Inside(Arc<Cloud>);

impl Hosts for Inside {
    fn up(&self, name: &str, identity: Option<Vec<u8>>, quiet: bool) -> String {
        self.0.host(name, identity, quiet)
    }

    fn down(&self, name: &str, deleted: bool) {
        match (deleted, self.0.names().iter().any(|n| n == name)) {
            (_, false) => {}
            (true, true) => self.0.lose(name),
            (false, true) => self.0.stop(name),
        }
    }
}

struct Ours(Fake, Maker);

impl Drivers for Ours {
    fn driver(
        &self,
        p: &SandboxProvider,
        key: &str,
        manager: &str,
    ) -> driver::Result<Arc<dyn Driver>> {
        assert_eq!(p.server, "");
        Ok(Arc::new(self.0.driver_of(key, manager)))
    }

    fn artifact(
        &self,
        arch: &'static str,
    ) -> futures::future::BoxFuture<'_, Result<Artifact, String>> {
        assert_eq!(arch, "amd64");
        self.1.artifact(arch)
    }
}

fn world(key: &'static str) -> (World, Fake) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut made = None;
    let slot = std::cell::RefCell::new(&mut made);
    let w = World::of(
        &|cloud| {
            let inside = Arc::new(Inside(Arc::clone(cloud)));
            let fake = rt.block_on(Fake::with(Some(inside)));
            **slot.borrow_mut() = Some(fake.clone());
            Arc::new(Ours(fake, Maker(Arc::clone(cloud))))
        },
        SandboxProvider {
            name: "E2B".into(),
            kind: SandboxKind::E2b,
            ..SandboxProvider::default()
        },
        key,
        |p| (p.cpus, p.memory_mb) = (1, 8192),
    );
    // The server lives as long as the test.
    std::mem::forget(rt);
    (w, made.unwrap())
}

#[test]
fn an_e2b_sandbox_from_nothing_to_deleted_and_back() {
    let (w, fake) = world(KEY);
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let check = check.unwrap();
    assert_eq!(check.error, "");
    assert!(!check.stops_when_done && !check.prices.is_empty());
    assert_eq!(check.max_run_min, 24 * 60);

    // The answer of the first call is lost: there is still one sandbox.
    fake.fault("POST /v2/sandboxes", Fault::After);
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    {
        let st = fake.state.lock();
        assert_eq!(st.sandboxes.len(), 1);
        let b = st.sandboxes.values().next().unwrap();
        assert!(b.metadata["workspace"].is_string());
        // Recur's template, of the profile's size.
        let t = st.templates.values().find(|t| t.id == b.template).unwrap();
        assert!(t.names[0].ends_with("-1c8192m"), "{:?}", t.names);
        // No key goes to the box: its agents' logins stay on the Manager.
        let env = String::from_utf8_lossy(&b.files[".recur-env"]).into_owned();
        assert!(!env.contains("GH_TOKEN"), "{env}");
        assert!(!env.contains("ANTHROPIC"), "{env}");
        assert!(!b.public, "its port takes its token");
    }
    let asleep = || {
        let b = w.sandbox(&id);
        b.is_some_and(|b| b.state == SandboxState::Finished && b.since == 0 && !b.unsaved)
    };
    until("asleep", asleep);
    fake.one(|b| assert_eq!((b.state, b.pauses), ("paused", 1)));
    // Of what E2B bills: one vCPU and 8 GiB.
    let row = w.sandbox(&id).unwrap();
    let per_hour = row.estimate.unwrap() / (row.ran as f64 / 3_600_000.);
    assert!(
        (per_hour - (0.0504 + 8. * 0.0162)).abs() < 0.01,
        "{per_hour}"
    );

    // A message resumes it, though the provider is slow to allow it.
    fake.fault(
        "GET /v2/sandboxes",
        Fault::Status(
            429,
            r#"{"code":429,"message":"rate limit exceeded"}"#,
            Some("1"),
        ),
    );
    w.send(&id, "and this").unwrap();
    assert_eq!(w.times("and this"), 1);
    fake.one(|b| assert_eq!(b.resumes, 1));
    until("asleep again", asleep);

    // Its end comes in the middle of work: it pauses by itself, and what was on disk is kept.
    w.send(&id, "a third").unwrap();
    fake.one(|b| b.until = now() - 1);
    until("the end is seen", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    w.send(&id, "a fourth").unwrap();
    assert_eq!(w.times("a fourth"), 1);
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("a third"));

    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    assert!(
        fake.state.lock().sandboxes.is_empty(),
        "nothing is left to pay for"
    );
    w.send(&id, "a fifth").unwrap();
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("a third"));
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || fake.state.lock().sandboxes.is_empty());
}

#[test]
fn what_e2b_refuses_is_said_with_what_to_do() {
    let (w, _) = world("an-old-key");
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let said = check.unwrap().error;
    assert!(said.contains("e2b.dev/dashboard"), "{said}");
    assert!(!said.contains("an-old-key"));
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    assert!(!why.is_empty() && !why.contains("an-old-key"), "{why}");
    w.act(&id, SandboxAction::Cancel).unwrap();
    until("off the list", || w.sandbox(&id).is_none());

    let (w, fake) = world(KEY);
    let limit = r#"{"code":429,"message":"You have reached the maximum number of concurrent E2B sandboxes (20)"}"#;
    fake.fault("POST /v2/sandboxes", Fault::Status(429, limit, None));
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    assert!(
        why.contains("concurrent E2B sandboxes (20)") && why.contains("Pause or delete some"),
        "{why}"
    );
    assert!(fake.state.lock().sandboxes.is_empty());
}
