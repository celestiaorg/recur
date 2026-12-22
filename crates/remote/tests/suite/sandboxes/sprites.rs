//! The Sprites driver through a Manager: its API as a fake server, real engines in the sprites,
//! reached through its port proxy.

use std::sync::Arc;

use recur_remote::Drivers;
use recur_runners::Artifact;
use recur_runners::driver::{self, Driver};
use recur_runners::sprites::fake::{Fake, Fault, Hosts, TOKEN, now};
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
        _: &SandboxProvider,
        key: &str,
        manager: &str,
    ) -> driver::Result<Arc<dyn Driver>> {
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
            name: "Sprites".into(),
            kind: SandboxKind::Sprites,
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
fn a_sprite_from_nothing_to_deleted_and_back() {
    let (w, fake) = world(TOKEN);
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let check = check.unwrap();
    assert_eq!(check.error, "");
    assert!(check.stops_when_done && !check.prices.is_empty());
    assert_eq!(check.max_run_min, 0);

    // The answer of the first call is lost: there is still one sprite.
    fake.fault("POST /v1/sprites", Fault::After);
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    {
        let st = fake.state.lock();
        assert_eq!(st.sprites.len(), 1);
        let b = st.sprites.values().next().unwrap();
        assert!(b.labels.iter().any(|l| l.starts_with("workspace:")));
        assert_eq!(b.memory, Some(8192));
        // No key is written into it: its agents' logins stay on the Manager.
        let env = String::from_utf8_lossy(&b.files[".recur-env"]).into_owned();
        assert!(
            env.contains("RECUR_SANDBOX=1") && !env.contains("GH_TOKEN"),
            "{env}"
        );
        // It ends by itself once its host is idle.
        assert!(b.env.contains("RECUR_SANDBOX_IDLE="), "{}", b.env);
    }
    let asleep = || {
        let b = w.sandbox(&id);
        b.is_some_and(|b| b.state == SandboxState::Finished && b.since == 0 && !b.unsaved)
    };
    until("asleep", asleep);
    assert_eq!(
        fake.state.lock().sprites.values().next().unwrap().status,
        "warm"
    );
    // Of what a sprite is given: eight vCPUs, and the memory it is limited to.
    let row = w.sandbox(&id).unwrap();
    let per_hour = row.estimate.unwrap() / (row.ran as f64 / 3_600_000.);
    assert!(
        (per_hour - (8. * 0.0385 + 8. * 0.021875)).abs() < 0.01,
        "{per_hour}"
    );

    // A message wakes it once, though the provider is slow to allow it.
    let wakes = || fake.state.lock().sprites.values().next().unwrap().wakes;
    let before = wakes();
    fake.fault(
        "GET /v1/sprites/recur-",
        Fault::Status(429, r#"{"error":"rate_limited"}"#, Some("1")),
    );
    w.send(&id, "and this").unwrap();
    assert_eq!(w.times("and this"), 1);
    assert_eq!(wakes() - before, 1, "{:#?}", fake.state.lock().log);
    until("asleep again", asleep);

    // Its end comes in the middle of work: the keeper lets go, and what was on disk is kept.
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
        fake.state.lock().sprites.is_empty(),
        "nothing is left to pay for"
    );
    w.send(&id, "a fifth").unwrap();
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("a third"));
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || fake.state.lock().sprites.is_empty());
}

#[test]
fn what_sprites_refuses_is_said_with_what_to_do() {
    let (w, _) = world("an-old-token");
    let provider = w.provider.clone();
    let check = w.call(move |s| async move { s.manager.check_sandbox_provider(&provider).await });
    let said = check.unwrap().error;
    assert!(said.contains("sprites.dev/account"), "{said}");
    assert!(!said.contains("an-old-token"));
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    assert!(!why.is_empty() && !why.contains("an-old-token"), "{why}");
    w.act(&id, SandboxAction::Cancel).unwrap();
    until("off the list", || w.sandbox(&id).is_none());

    let (w, fake) = world(TOKEN);
    let limit = r#"{"error":"concurrent_sprite_limit_exceeded","message":"3 of 3 sprites run at once","upgrade_available":true,"upgrade_message":"","upgrade_url":"https://sprites.dev/upgrade"}"#;
    fake.fault("POST /v1/sprites", Fault::Status(429, limit, None));
    let id = w.start("do the work");
    w.is(&id, SandboxState::Failed);
    let why = w.sandbox(&id).unwrap().why;
    assert!(
        why.contains("3 of 3 sprites run at once") && why.contains("Delete sandboxes"),
        "{why}"
    );
    assert!(fake.state.lock().sprites.is_empty());
}
