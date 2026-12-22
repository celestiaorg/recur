//! The Vercel driver through a Manager: its API as a fake server, real engines in the boxes.

use std::sync::Arc;

use recur_remote::Drivers;
use recur_runners::Artifact;
use recur_runners::driver::{self, Driver};
use recur_runners::vercel::fake::{Fake, Fault, Hosts, TOKEN, now};
use recur_services::api::{SandboxAction, SandboxKind, SandboxProvider, SandboxState};

use super::cloud::{Cloud, Maker};
use super::{World, until};

struct Inside(Arc<Cloud>);

impl Hosts for Inside {
    fn up(&self, name: &str, identity: Option<Vec<u8>>, quiet: bool) -> String {
        self.0
            .host(name, identity, quiet)
            .replace("ws://", "http://")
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
        assert_eq!((&*p.team, &*p.project), ("team_1", "prj_1"));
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

fn world(token: &'static str) -> (World, Fake) {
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
            name: "Vercel".into(),
            kind: SandboxKind::Vercel,
            team: "team_1".into(),
            project: "prj_1".into(),
            ..SandboxProvider::default()
        },
        token,
        |p| (p.cpus, p.memory_mb) = (1, 8192),
    );
    // The server lives as long as the test.
    std::mem::forget(rt);
    (w, made.unwrap())
}

#[test]
fn a_vercel_box_from_nothing_to_deleted_and_back() {
    let (w, fake) = world(TOKEN);
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let check = check.unwrap();
    assert_eq!(check.error, "");
    assert!(!check.stops_when_done && !check.prices.is_empty());

    // The answer of the first call is lost: there is still one box.
    fake.fault("POST /v4/sandboxes", Fault::After);
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    {
        let st = fake.state.lock();
        assert_eq!(st.boxes.len(), 1);
        let b = st.boxes.values().next().unwrap();
        // No key goes to the box: its agents' logins stay on the Manager.
        let env = b.files.iter().find(|(n, _)| n.ends_with(".recur-env"));
        let env = String::from_utf8_lossy(env.expect("an env file").1).into_owned();
        assert!(
            env.contains("RECUR_SANDBOX=1") && !env.contains("GH_TOKEN"),
            "{env}"
        );
        assert!(!env.contains("ANTHROPIC"), "{env}");
    }
    let asleep = || {
        let b = w.sandbox(&id);
        b.is_some_and(|b| b.state == SandboxState::Finished && b.since == 0 && !b.unsaved)
    };
    until("asleep", asleep);
    let row = w.sandbox(&id).unwrap();
    assert!(row.estimate.is_some_and(|e| e > 0.), "{row:?}");
    // Of what Vercel gives for this much memory: four CPUs and 8 GB.
    let most = |w: &World| {
        let b = w.sandbox(&id).unwrap();
        b.estimate.unwrap() / (b.ran as f64 / 3_600_000.)
    };
    assert!((most(&w) - (4. * 0.128 + 8. * 0.0212)).abs() < 0.01);

    // A message wakes it in a new session, though the provider is slow to allow it.
    fake.fault(
        "GET /v2/sandboxes/recur-",
        Fault::Status(429, "rate_limited", Some("1")),
    );
    w.send(&id, "and this").unwrap();
    assert_eq!(w.times("and this"), 1);
    assert_eq!(fake.state.lock().boxes.values().next().unwrap().sessions, 2);
    until("asleep again", asleep);

    // It ends at its time in the middle of work: what was on disk is kept.
    w.send(&id, "a third").unwrap();
    {
        let mut st = fake.state.lock();
        let b = st.boxes.values_mut().next().unwrap();
        b.until = now() - 1;
    }
    until("the end is seen", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    w.send(&id, "a fourth").unwrap();
    assert_eq!(w.times("a fourth"), 1);
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("a third"));

    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    {
        let st = fake.state.lock();
        assert!(
            st.boxes.is_empty() && st.snapshots.is_empty(),
            "nothing is left to pay for"
        );
    }
    w.send(&id, "a fifth").unwrap();
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("a third"));
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || fake.state.lock().boxes.is_empty());
}

#[test]
fn what_vercel_refuses_is_said_with_what_to_do() {
    let (w, _) = world("an-old-token");
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let said = check.unwrap().error;
    assert!(
        said.contains("Settings")
            || said.contains("token")
            || said.contains("key")
            || said.contains("Edit"),
        "{said}"
    );
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    println!("{why}");
    assert!(!why.is_empty() && !why.contains("an-old-token"));
    w.act(&id, SandboxAction::Cancel).unwrap();
    until("off the list", || w.sandbox(&id).is_none());
    let (w, fake) = world(TOKEN);
    fake.fault(
        "POST /v4/sandboxes",
        Fault::Status(402, "payment_required", None),
    );
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    println!("{}", w.sandbox(&id).unwrap().why);
    assert!(fake.state.lock().boxes.is_empty());
}
