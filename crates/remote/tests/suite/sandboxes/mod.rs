//! Sandboxes through a Manager, with real engines in the boxes and a provider that can fail, lose
//! boxes and go away.

mod agents;
mod cloud;
mod e2b;
mod hostile;
mod model;
mod sprites;
mod trust;
mod update;
mod vercel;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use recur_agent_tools::AskUserRequest;
use recur_domain::{Workspace, WorkspaceStart};
use recur_runners::driver::{Access, Error};
use recur_services::Result;
use recur_services::api::{
    Sandbox, SandboxAction, SandboxLimits, SandboxProfile, SandboxProvider, SandboxSettings,
    SandboxStart, SandboxState, sandbox_place,
};

use crate::moves::liar::Marks;
use crate::moves::world::{Node, Turns, git, origin_moves, until_seen};
use cloud::{Cloud, Maker};

thread_local! {
    static LAST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Says what a sandbox was last seen as when it does not come to pass.
fn until(what: &str, ok: impl FnMut() -> bool) {
    until_seen(what, ok, || LAST.with_borrow(Clone::clone));
}

fn now() -> i64 {
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    now.as_millis() as i64
}

pub struct World {
    pub m: Node,
    pub cloud: Arc<Cloud>,
    pub turns: Turns,
    pub profile: String,
    pub provider: String,
}

impl World {
    pub fn new() -> Self {
        Self::with(|_| {})
    }

    pub fn with(f: impl FnOnce(&mut SandboxProfile)) -> Self {
        let cloud = SandboxProvider {
            name: "Cloud".into(),
            ..SandboxProvider::default()
        };
        Self::of(&|c| Arc::new(Maker(Arc::clone(c))), cloud, "", f)
    }

    /// With other drivers and a provider at them.
    pub fn of(
        drivers: &dyn Fn(&Arc<Cloud>) -> Arc<dyn recur_remote::Drivers>,
        provider: SandboxProvider,
        key: &'static str,
        f: impl FnOnce(&mut SandboxProfile),
    ) -> Self {
        let turns = Turns::default();
        let mut m = Node::manager(&turns);
        // A remote that nothing answers at: the code comes in a bundle.
        let repo = m.repo.clone();
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://localhost:9/acme/app",
            ],
        );
        let cloud = Cloud::new(&turns);
        m.kill();
        m.drivers = Some(drivers(&cloud));
        m.boot();
        let mut w = Self {
            m,
            cloud,
            turns,
            profile: String::new(),
            provider: String::new(),
        };
        let id =
            w.call(move |s| async move { s.manager.save_sandbox_provider(&provider, key).await });
        w.provider = id.unwrap();
        // The one that connecting the first provider made.
        let made = w.settings().profiles.into_iter().next();
        let mut profile = SandboxProfile {
            id: made.expect("a profile to begin with").id,
            name: "Cloud box".into(),
            // Of the tests' minutes, which are a second. No test that is slow comes to its end.
            run_min: 300,
            cap_min: 600,
            idle_min: 1,
            ..SandboxProfile::default()
        };
        f(&mut profile);
        w.profile = w
            .call(move |s| async move { s.manager.save_sandbox_profile(&profile).await })
            .unwrap();
        w
    }

    pub fn call<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        &self,
        f: impl FnOnce(recur_services::Services) -> F,
    ) -> T {
        let call = f(self.m.all());
        self.m.run(call)
    }

    pub fn project(&self) -> String {
        let all = self.call(|s| async move { s.projects.list_projects().await.unwrap() });
        let app = all.iter().find(|p| p.join_key.ends_with("acme/app"));
        app.expect("project").id.clone()
    }

    pub fn start_with(&self, f: impl FnOnce(&mut SandboxStart)) -> Result<String> {
        let mut start = SandboxStart {
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            start: WorkspaceStart {
                project_id: self.project(),
                base_branch: "main".into(),
                mode: "agent".into(),
                model: "sonnet".into(),
                text: "do the work".into(),
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        f(&mut start);
        self.call(move |s| async move { s.manager.start_sandbox(&start).await })
    }

    pub fn start(&self, text: &str) -> String {
        self.start_with(|s| s.start.text = text.into()).unwrap()
    }

    pub fn sandbox(&self, id: &str) -> Option<Sandbox> {
        let all = self.m.all().machines.sandboxes().boxes;
        let found = all.into_iter().find(|b| b.workspace_id == id);
        LAST.set(format!("{found:?}"));
        found
    }

    pub fn state(&self, id: &str) -> Option<SandboxState> {
        self.sandbox(id).map(|b| b.state)
    }

    pub fn is(&self, id: &str, want: SandboxState) {
        let end = std::time::Instant::now() + crate::moves::world::PATIENCE;
        loop {
            let b = self.sandbox(id);
            if b.as_ref().is_some_and(|b| b.state == want) {
                return;
            }
            assert!(std::time::Instant::now() < end, "never {want:?}: {b:?}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    pub fn safe(&self, id: &str) {
        until("safe", || {
            let b = self.sandbox(id);
            assert!(
                b.as_ref().is_none_or(|b| b.state != SandboxState::Failed),
                "{b:?}"
            );
            b.is_some_and(|b| b.safe)
        });
    }

    pub fn act(&self, id: &str, a: SandboxAction) -> Result<()> {
        let id = id.to_owned();
        self.call(move |s| async move { s.manager.sandbox_action(&id, a).await })
    }

    pub fn send(&self, id: &str, text: &str) -> Result<String> {
        let (id, text) = (id.to_owned(), text.to_owned());
        self.call(move |s| async move { crate::moves::world::send(&s, &id, &text).await })
    }

    /// How often an agent was asked this.
    pub fn times(&self, text: &str) -> usize {
        self.turns.lock().iter().filter(|(_, t)| t == text).count()
    }

    pub fn did(&self, text: &str) {
        until(text, || self.times(text) > 0);
    }

    pub fn reboot(&mut self) {
        self.m.kill();
        self.m.boot();
    }

    /// Has the Manager stop at a point of its next work, and start again.
    pub fn crash_at(&mut self, point: &str, f: impl FnOnce(&Self)) {
        self.m.stop_at(point);
        f(self);
        until(point, || self.m.stopped());
        self.reboot();
    }

    /// The boxes are connected anew, so that all they list is read again.
    pub fn read_again(&self, id: &str) {
        let key = self.sandbox(id).unwrap().machine;
        let machines = self.m.all().machines;
        let up = || {
            let all = machines.list();
            all.iter().any(|m| m.key == key && m.connected())
        };
        self.cloud.link(false);
        until("the link is lost", || !up());
        self.cloud.link(true);
        until("and back", || {
            machines.retry(&key);
            up()
        });
    }

    pub fn settings(&self) -> SandboxSettings {
        self.call(|s| async move { s.manager.sandbox_settings().await.unwrap() })
    }

    pub fn list(&self) -> Vec<Workspace> {
        self.call(|s| async move { s.workspaces.list_workspaces().await.unwrap() })
    }

    pub fn limits(&self, at_once: i64, month_hours: i64) {
        let l = SandboxLimits {
            at_once,
            month_hours,
        };
        self.call(move |s| async move { s.manager.set_sandbox_limits(&l).await })
            .unwrap();
    }
}

#[test]
fn a_sandbox_from_the_first_message_to_sleep_and_back() {
    let w = World::new();
    let id = w.start("do the work");
    // Its row is there at once, with the project it is of.
    let row = w.list().into_iter().find(|x| x.id == id).expect("a row");
    assert_eq!((row.project_id, &*row.short), (w.project(), "do the work"));
    w.safe(&id);
    w.did("do the work");
    let row = w.list().into_iter().filter(|x| x.id == id).count();
    assert_eq!(row, 1, "one row");
    // Nothing of a person's was in it while its network was open.
    let exposed = w.cloud.boxes.lock().values().any(|b| b.exposed);
    assert!(!exposed);
    until("finished", || {
        w.sandbox(&id).is_some_and(|b| {
            b.state == SandboxState::Finished && b.since == 0 && !b.unsaved && !b.deleted
        })
    });
    assert!(w.cloud.running().is_empty());
    assert_eq!(w.times("do the work"), 1);
    // Looking at it, listing and reading do not wake it.
    let wakes = w.cloud.count("wake");
    let id2 = id.clone();
    let items = w
        .call(move |s| async move { s.workspaces.workspace_chat_items(&id2, "PA").await.unwrap() });
    assert!(
        items.iter().any(|i| i.text.contains("do the work")),
        "{items:?}"
    );
    let id2 = id.clone();
    let text = w.call(move |s| async move {
        s.code
            .read_file("app", &id2, "turns.txt")
            .await
            .unwrap()
            .content
    });
    assert!(text.contains("do the work"));
    let id2 = id.clone();
    let none = w.call(move |s| async move { s.code.read_file("app", &id2, "no.txt").await });
    let why = none.unwrap_err().message;
    assert!(why.contains("Wake it to open"), "{why}");
    w.list();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(w.cloud.count("wake"), wakes);
    // Sending does, and what was sent is done once.
    w.send(&id, "and this").unwrap();
    assert_eq!(w.times("and this"), 1);
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("and this"));
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    assert_eq!(w.cloud.names().len(), 1);
    let b = w.sandbox(&id).unwrap();
    assert!(b.estimate.is_none() && b.ran > 0, "{b:?}");
}

#[test]
fn a_crash_in_any_step_of_starting_leaves_one_box_and_one_message() {
    for point in [
        "sbx:recorded",
        "sbx:asked",
        "sbx:created",
        "sbx:project",
        "sbx:code",
        "sbx:begun",
        "sbx:delivered",
    ] {
        println!("at {point}");
        let mut w = World::new();
        w.m.stop_at(point);
        let start = {
            let (s, profile, project) = (w.m.all(), w.profile.clone(), w.project());
            let provider = w.provider.clone();
            w.m.spawn(async move {
                let start = SandboxStart {
                    provider,
                    profile,
                    start: WorkspaceStart {
                        project_id: project,
                        base_branch: "main".into(),
                        mode: "agent".into(),
                        model: "sonnet".into(),
                        text: "do the work".into(),
                        ..WorkspaceStart::default()
                    },
                    ..SandboxStart::default()
                };
                s.manager.start_sandbox(&start).await
            })
        };
        until(point, || w.m.stopped());
        drop(start);
        w.reboot();
        let all = w.m.all().machines.sandboxes().boxes;
        assert_eq!(all.len(), 1, "{point}");
        let id = all[0].workspace_id.clone();
        w.safe(&id);
        w.did("do the work");
        until("asleep", || w.cloud.running().is_empty());
        assert_eq!(w.times("do the work"), 1, "{point}");
        assert_eq!(w.cloud.names().len(), 1, "{point}");
        w.is(&id, SandboxState::Finished);
    }
}

#[test]
fn a_laptop_that_is_closed_finds_the_result() {
    let mut w = World::new();
    *w.cloud.pace.lock() = Duration::from_millis(800);
    let id = w.start("long work");
    w.safe(&id);
    w.m.kill();
    // The agent goes on, and the box ends when it is done.
    w.did("long work");
    let name = w.cloud.names()[0].clone();
    until("done", || w.cloud.file(&id, "turns.txt").is_some());
    until("idle", || w.cloud.with(|n| !n.engine().activity().working));
    w.cloud.stop(&name);
    w.m.boot();
    // It is woken once, only to be read.
    until("collected", || {
        w.sandbox(&id)
            .is_some_and(|b| b.state == SandboxState::Finished && !b.unsaved && b.since == 0)
    });
    let id2 = id.clone();
    let text = w.call(move |s| async move {
        s.code
            .read_file("app", &id2, "turns.txt")
            .await
            .unwrap()
            .content
    });
    assert!(text.contains("long work"));
    assert_eq!(w.times("long work"), 1);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(w.cloud.count("wake"), 1);

    // Still running when it is back.
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let (s, id2) = (w.m.all(), id.clone());
    let sent =
        w.m.spawn(async move { crate::moves::world::send(&s, &id2, "longer work").await });
    w.did("longer work");
    w.reboot();
    drop(sent);
    w.is(&id, SandboxState::Running);
    *w.cloud.pace.lock() = Duration::ZERO;
    w.is(&id, SandboxState::Finished);
    assert_eq!(w.times("longer work"), 1);
}

#[test]
fn crashes_of_sleeping_and_waking_lose_nothing() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    for point in ["sbx:saved", "sbx:slept"] {
        w.crash_at(point, |_| {});
        until("asleep", || w.cloud.running().is_empty());
        until("shown", || w.sandbox(&id).is_some_and(|b| b.since == 0));
        w.send(&id, point).unwrap();
        assert_eq!(w.times(point), 1);
    }
    until("asleep", || w.cloud.running().is_empty());
    for point in ["sbx:wake", "sbx:woken"] {
        w.m.stop_at(point);
        let (s, id2) = (w.m.all(), id.clone());
        let sent =
            w.m.spawn(async move { crate::moves::world::send(&s, &id2, "lost").await });
        until(point, || w.m.stopped());
        w.reboot();
        drop(sent);
        // Nothing was sent: the person sends it again.
        w.send(&id, point).unwrap();
        assert_eq!(w.times(point), 1);
        assert!(w.times("lost") == 0, "{point}");
        until("asleep", || w.cloud.running().is_empty());
    }
    assert_eq!(w.cloud.names().len(), 1);
}

#[test]
fn one_put_back_to_sleep_as_it_wakes_runs_nothing() {
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    until("asleep", || {
        w.cloud.running().is_empty() && w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    // Its host is not reached, so it stays waking until a person changes their mind.
    w.cloud.silent.store(true, Ordering::Relaxed);
    let (s, id2) = (w.m.all(), id.clone());
    let sent =
        w.m.spawn(async move { crate::moves::world::send(&s, &id2, "not now").await });
    until("waking", || w.sandbox(&id).is_some_and(|b| b.waking()));
    w.act(&id, SandboxAction::Sleep).unwrap();
    w.cloud.silent.store(false, Ordering::Relaxed);
    w.cloud.link(true);
    let sent = w.call(move |_| async move { sent.await.unwrap() });
    let why = sent.unwrap_err().message;
    assert!(why.contains("Put back to sleep"), "{why}");
    until("asleep again", || {
        w.cloud.running().is_empty() && w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    assert_eq!(w.times("not now"), 0);
    // The next message wakes it as ever.
    w.send(&id, "now").unwrap();
    assert_eq!(w.times("now"), 1);
}

#[test]
fn a_finished_one_is_deleted_once_it_is_kept_and_goes_on_from_there() {
    let mut w = World::with(|p| p.delete_finished = true);
    let id = w.start("one");
    w.safe(&id);
    for point in ["sbx:kept", "sbx:deleted"] {
        w.crash_at(point, |_| {});
        until("deleted", || {
            w.cloud.names().is_empty() && w.sandbox(&id).is_some_and(|b| b.deleted)
        });
        // Reading it is reading its save.
        let id2 = id.clone();
        let items = w.call(move |s| async move {
            s.workspaces.workspace_chat_items(&id2, "PA").await.unwrap()
        });
        assert!(items.iter().any(|i| i.text.contains("one")));
        // Sending makes it again, as the same workspace with all of it.
        let before = w.cloud.count("create");
        w.send(&id, point).unwrap();
        assert!(w.cloud.count("create") > before);
        assert_eq!((w.times(point), w.times("one")), (1, 1));
        assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("one"));
        assert_eq!(w.cloud.names().len(), 1);
        w.cloud.with(|n| assert!(n.owns(&id)));
    }
    // A crash while it is made again.
    until("deleted", || w.cloud.names().is_empty());
    w.m.stop_at("sbx:restored");
    let (s, id2) = (w.m.all(), id.clone());
    let sent =
        w.m.spawn(async move { crate::moves::world::send(&s, &id2, "lost").await });
    until("restored", || w.m.stopped());
    w.reboot();
    drop(sent);
    w.send(&id, "again").unwrap();
    assert_eq!((w.times("again"), w.times("lost")), (1, 0));
    assert_eq!(w.cloud.names().len(), 1);
}

#[test]
fn nothing_is_deleted_that_no_save_has() {
    let w = World::with(|p| p.delete_finished = true);
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let tree = w.cloud.with(|n| n.row(&id).unwrap().worktree_path);
    std::fs::write(std::path::Path::new(&tree).join(".env.local"), "KEY=1").unwrap();
    *w.cloud.pace.lock() = Duration::ZERO;
    until("kept", || {
        w.sandbox(&id).is_some_and(|b| b.why.contains(".env.local"))
    });
    until("asleep", || w.sandbox(&id).is_some_and(|b| b.since == 0));
    assert_eq!(w.cloud.names().len(), 1);
    assert!(!w.sandbox(&id).unwrap().deleted);
    // A person may let go of it.
    w.act(&id, SandboxAction::Discard).unwrap();
    until("gone", || w.cloud.names().is_empty());
    until("shown", || w.sandbox(&id).is_some_and(|b| b.deleted));
    // And of its row.
    w.act(&id, SandboxAction::Remove).unwrap();
    until("no row", || w.list().iter().all(|x| x.id != id));
    until("no box", || w.sandbox(&id).is_none());
    assert!(w.m.all().machines.list().is_empty());
}

#[test]
fn a_question_outlives_sleep_and_its_answer_wakes_the_box_once() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.with(|n| {
        let eng = n.engine();
        let id = id.clone();
        n.run(async move {
            eng.ask_user(
                &id,
                "PA",
                AskUserRequest {
                    question: "Which color?".into(),
                    ..AskUserRequest::default()
                },
            )
        });
    });
    w.is(&id, SandboxState::NeedsYou);
    until("asleep", || {
        w.cloud.running().is_empty() && w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    assert_eq!(w.state(&id), Some(SandboxState::NeedsYou));
    w.reboot();
    let asked = w.call(|s| async move { s.questions.list_pending_questions().await.unwrap() });
    assert_eq!(asked.len(), 1, "{asked:?}");
    let q = asked[0].id.clone();
    assert!(q.contains('~'), "{q}");
    w.call(move |s| async move { s.questions.answer_question(&q, "Blue", "", &[]).await })
        .unwrap();
    let answered = || {
        let turns = w.turns.lock();
        turns
            .iter()
            .filter(|(_, t)| t.contains("Continue with this answer"))
            .count()
    };
    until("resumed", || answered() == 1);
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    assert_eq!(answered(), 1);
    let asked = w.call(|s| async move { s.questions.list_pending_questions().await.unwrap() });
    assert!(asked.is_empty(), "{asked:?}");
}

#[test]
fn a_provider_is_checked_before_it_is_kept_and_comes_with_a_profile() {
    let w = World::new();
    let more = SandboxProvider {
        name: "Another".into(),
        ..SandboxProvider::default()
    };
    let probe = more.clone();
    let check = w.call(move |s| async move { s.manager.probe_sandbox_provider(&probe).await });
    assert_eq!(check.unwrap().error, "");
    assert_eq!(w.settings().providers.len(), 1, "a probe keeps nothing");

    let id = w.call(move |s| async move { s.manager.save_sandbox_provider(&more, "").await });
    let id = id.unwrap();
    let profiles = w.settings().profiles;
    assert_eq!(profiles.len(), 1, "profiles are shared, not made again");
    // New workspace offers it at once, with every profile.
    until("offered", || {
        let all = w.m.all().machines.sandboxes().choices;
        all.iter().any(|c| {
            (c.provider == id && c.profile == profiles[0].id) && c.provider_name == "Another"
        })
    });
    // Removing the provider keeps the profiles.
    let gone = id.clone();
    w.call(move |s| async move { s.manager.delete_sandbox_provider(&gone).await })
        .unwrap();
    assert_eq!(w.settings().profiles, profiles);
    let all = w.m.all().machines.sandboxes().choices;
    assert!(!all.iter().any(|c| c.provider == id));
}

#[test]
fn a_provider_turned_off_is_not_offered_and_keeps_its_check() {
    let w = World::new();
    let id = w.provider.clone();
    w.call(move |s| async move { s.manager.check_sandbox_provider(&id).await })
        .unwrap();
    let mut p = w.settings().providers.remove(0);
    p.off = true;
    w.call(move |s| async move { s.manager.save_sandbox_provider(&p, "").await })
        .unwrap();
    until("not offered", || {
        w.m.all().machines.sandboxes().choices.is_empty()
    });
    assert!(
        w.settings().checks.contains_key(&w.provider),
        "still known to work"
    );
    let no = w.start_with(|_| {}).unwrap_err();
    assert!(no.message.contains("turned off"), "{no}");
    let mut p = w.settings().providers.remove(0);
    p.off = false;
    w.call(move |s| async move { s.manager.save_sandbox_provider(&p, "").await })
        .unwrap();
    until("offered", || {
        !w.m.all().machines.sandboxes().choices.is_empty()
    });
}

#[test]
fn limits_hold_at_the_manager() {
    let w = World::new();
    *w.cloud.pace.lock() = Duration::from_secs(600);
    w.limits(1, 0);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    let e = w.start_with(|_| {}).unwrap_err();
    assert!(e.message.contains("limit"), "{e}");
    let choice = &w.m.all().machines.sandboxes().choices[0];
    assert!(!choice.why_not.is_empty());
    // It says that it works for ever, and is stopped all the same.
    w.act(&id, SandboxAction::Sleep).unwrap();
    until("asleep", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });
    w.act(&id, SandboxAction::Delete).unwrap();
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    assert!(w.settings().used > 0);
}

#[test]
fn a_month_that_is_used_up_starts_and_wakes_nothing() {
    let mut w = World::new();
    let id = w.start("do the work");
    w.safe(&id);
    until("asleep", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });
    let wakes = w.cloud.count("wake");
    w.m.kill();
    // Of this month, as if it had been a long one.
    let file = w.m.dir.join("data/sandboxes/config.json");
    let mut c: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let used = c["used"].as_object_mut().unwrap();
    for hours in used.values_mut() {
        *hours = (2 * 3_600_000).into();
    }
    std::fs::write(&file, c.to_string()).unwrap();
    w.m.boot();
    w.limits(4, 1);
    let why = w.start_with(|_| {}).unwrap_err().message;
    assert!(why.contains("month"), "{why}");
    let why = w.send(&id, "more").unwrap_err().message;
    assert!(why.contains("month"), "{why}");
    assert_eq!(w.cloud.count("wake"), wakes);
    // What is there can still be read, and goes on with a higher limit.
    w.limits(4, 10);
    w.send(&id, "more").unwrap();
    assert_eq!(w.times("more"), 1);
}

#[test]
fn what_is_due_wakes_it_while_the_manager_is_on_and_late_when_it_was_not() {
    let mut w = World::new();
    let id = w.start("do the work");
    w.safe(&id);
    until("asleep", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });
    let wakes = w.cloud.count("wake");
    let file = w.m.dir.join(format!("data/sandboxes/boxes/{id}.json"));
    for ago in [-1500, 3_600_000] {
        w.m.kill();
        let mut r: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        r["nextDue"] = (now() - ago).into();
        std::fs::write(&file, r.to_string()).unwrap();
        let before = w.cloud.count("wake");
        w.m.boot();
        until("woken", || w.cloud.count("wake") == before + 1);
        until("asleep again", || {
            w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
        });
    }
    assert_eq!(w.cloud.count("wake"), wakes + 2, "and once each");
}

#[test]
fn a_port_wakes_it_when_a_person_opens_it_and_not_by_itself() {
    let w = World::new();
    let id = w.start("do the work");
    w.safe(&id);
    let asleep = || w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved);
    until("asleep", asleep);
    let wakes = w.cloud.count("wake");
    let machines = w.m.all().machines;
    let (m, it) = (Arc::clone(&machines), id.clone());
    let f = w.call(move |_| async move { m.forward(&it, 0).await });
    let f = f.unwrap();
    assert_eq!(w.cloud.count("wake"), wakes + 1);
    // A forward and a connection that are merely open let it sleep, and what comes to it then
    // is refused.
    let held = std::net::TcpStream::connect(("127.0.0.1", f.local)).unwrap();
    until("asleep again", asleep);
    for _ in 0..3 {
        use std::io::{Read as _, Write as _};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", f.local)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        let _ = s.write_all(b"GET / HTTP/1.0\r\n\r\n");
        let _ = s.read(&mut [0; 16]);
    }
    assert_eq!(w.cloud.count("wake"), wakes + 1);
    drop(held);
    machines.stop_forward(&id, 0);
}

#[test]
fn work_that_never_ends_ends_at_its_cap() {
    let w = World::with(|p| {
        p.run_min = 5;
        p.cap_min = 5;
    });
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("for ever");
    w.safe(&id);
    w.did("for ever");
    until("stopped", || {
        w.cloud.running().is_empty() && w.sandbox(&id).is_some_and(|b| b.since == 0)
    });
    let b = w.sandbox(&id).unwrap();
    assert!(b.why.contains("max run time"), "{b:?}");
}

#[test]
fn what_fails_says_why_and_what_to_do_and_leaves_no_box() {
    let w = World::new();
    for (op, e, says) in [
        ("create", Error::quota("10 of 10"), "quota reached"),
        (
            "create",
            Error::Auth("expired".into()),
            "Settings > Sandboxes",
        ),
        (
            "create",
            Error::Rejected("no such region".into()),
            "no such region",
        ),
    ] {
        w.cloud.faults.lock().push_back((op, e));
        let id = w.start_with(|_| {}).unwrap();
        w.is(&id, SandboxState::Failed);
        let b = w.sandbox(&id).unwrap();
        assert!(b.why.contains(says), "{}", b.why);
        assert!(w.cloud.names().is_empty());
        // Its row stays, with the message, until a person gives it up or tries again.
        assert!(w.list().iter().any(|x| x.id == id));
        w.act(&id, SandboxAction::Cancel).unwrap();
        until("gone", || w.sandbox(&id).is_none());
    }
    // It can be tried again.
    w.cloud
        .faults
        .lock()
        .push_back(("create", Error::quota("full")));
    let id = w.start("after all");
    w.is(&id, SandboxState::Failed);
    w.act(&id, SandboxAction::Retry).unwrap();
    w.safe(&id);
    w.did("after all");
    w.is(&id, SandboxState::Finished);

    // The provider is away: what runs goes on, and what waits says for what.
    w.cloud.down.store(true, Ordering::Relaxed);
    let id2 = w.start_with(|s| s.start.text = "later".into()).unwrap();
    until("waits", || {
        w.sandbox(&id2)
            .is_some_and(|b| b.now.contains("Can't reach"))
    });
    assert_eq!(w.state(&id2), Some(SandboxState::Starting));
    w.cloud.down.store(false, Ordering::Relaxed);
    w.safe(&id2);
    w.did("later");
    assert_eq!(w.times("later"), 1);
}

#[test]
fn one_that_is_lost_says_so_and_goes_on_elsewhere() {
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    let name = w.cloud.names()[0].clone();
    // All of it is saved: nothing is lost with the box.
    w.cloud.lose(&name);
    w.send(&id, "two").unwrap();
    assert_eq!((w.times("two"), w.cloud.names().len()), (1, 1));
    until("saved", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });

    // Work that no save had is lost, and the rest goes on from the save.
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let (s, id2) = (w.m.all(), id.clone());
    let sent =
        w.m.spawn(async move { crate::moves::world::send(&s, &id2, "three").await });
    w.did("three");
    let name = w.cloud.names()[0].clone();
    *w.cloud.pace.lock() = Duration::ZERO;
    w.cloud.lose(&name);
    drop(sent);
    w.is(&id, SandboxState::Lost);
    assert!(w.sandbox(&id).unwrap().why.contains("backup"));
    let id2 = id.clone();
    w.call(move |s| async move { s.manager.recover_workspace(&id2, "").await })
        .unwrap();
    until("here", || w.m.owns(&id));
    assert!(w.m.file(&id, "turns.txt").unwrap().contains("two"));
    until("forgotten", || w.sandbox(&id).is_none());
}

#[test]
fn a_workspace_moves_in_and_out() {
    let w = World::new();
    let ws = w.m.workspace("mine");
    let id = ws.id.clone();
    w.m.send(&id, "here").unwrap();
    let tree = std::path::PathBuf::from(&ws.worktree_path);
    std::fs::write(tree.join("draft.txt"), "not committed").unwrap();
    let moved = w
        .start_with(|s| {
            s.workspace_id = id.clone();
            s.start = WorkspaceStart::default();
        })
        .unwrap();
    assert_eq!(moved, id);
    w.safe(&id);
    w.cloud.with(|n| assert!(n.owns(&id)));
    assert!(!w.m.owns(&id));
    assert_eq!(w.cloud.file(&id, "draft.txt").unwrap(), "not committed");
    w.send(&id, "there").unwrap();
    assert_eq!(w.times("there"), 1);
    until("asleep", || w.cloud.running().is_empty());
    until("shown", || w.sandbox(&id).is_some_and(|b| b.since == 0));
    // Asleep, its files are its save's: the row still says where they are.
    let row = w.list().into_iter().find(|r| r.id == id).unwrap();
    assert!(!row.worktree_path.is_empty(), "{row:?}");
    // Out of a sleeping one.
    let id2 = id.clone();
    w.call(move |s| async move { s.manager.move_workspace(&id2, "", false).await })
        .unwrap();
    until("back", || w.m.owns(&id));
    assert_eq!(w.m.file(&id, "draft.txt").unwrap(), "not committed");
    assert!(w.m.file(&id, "turns.txt").unwrap().contains("there"));
    // Nothing is left of the box.
    until("gone", || {
        w.cloud.names().is_empty() && w.sandbox(&id).is_none()
    });

    // In again, deleted, and out of its save.
    w.start_with(|s| {
        s.workspace_id = id.clone();
        s.start = WorkspaceStart::default();
    })
    .unwrap();
    w.safe(&id);
    // On its way to sleep it is not.
    until("deleting", || w.act(&id, SandboxAction::Delete).is_ok());
    until("deleted", || w.sandbox(&id).is_some_and(|b| b.deleted));
    let id2 = id.clone();
    w.call(move |s| async move { s.manager.move_workspace(&id2, "", false).await })
        .unwrap();
    until("back", || w.m.owns(&id));
    until("forgotten", || w.sandbox(&id).is_none());
}

impl World {
    /// Another profile, larger, and a workspace in a box of the first that stays awake.
    fn to_move(&self) -> (String, String) {
        let big = SandboxProfile {
            name: "Big".into(),
            cpus: 8,
            memory_mb: 16 << 10,
            run_min: 300,
            cap_min: 600,
            idle_min: 120,
            ..SandboxProfile::default()
        };
        let big = self
            .call(move |s| async move { s.manager.save_sandbox_profile(&big).await })
            .unwrap();
        let id = self.start("one");
        self.safe(&id);
        self.did("one");
        (id, big)
    }

    fn move_to(&self, id: &str, profile: &str) -> Result<String> {
        let (id, to) = (id.to_owned(), sandbox_place(&self.provider, profile));
        self.call(move |s| async move { s.manager.move_workspace(&id, &to, false).await })
    }
}

#[test]
fn a_workspace_in_a_sandbox_moves_into_a_new_one_of_another_profile() {
    let w = World::with(|p| p.idle_min = 120);
    let (id, big) = w.to_move();
    let session = w
        .cloud
        .with(|n| n.dir.join("data/workspaces").join(&id).join("cli/PA"));
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("session.jsonl"), "its session").unwrap();
    w.send(&id, "two").unwrap();
    let old = w.cloud.names();

    // Offered: a new sandbox of every profile but the one it is in.
    let project = w.project();
    let places = w.m.all().machines.move_places(&id, &project, false);
    let keys: Vec<_> = places.iter().map(|p| p.key.as_str()).collect();
    assert!(
        keys.contains(&&*sandbox_place(&w.provider, &big)),
        "{keys:?}"
    );
    assert!(!keys.contains(&&*sandbox_place(&w.provider, &w.profile)));
    assert!(w.move_to(&id, &w.profile).is_err());

    assert_eq!(w.move_to(&id, &big).unwrap(), id);
    until("moved", || {
        let b = w.sandbox(&id);
        let names = w.cloud.names();
        b.is_some_and(|b| b.profile == big && b.since != 0) && names.len() == 1 && names != old
    });
    assert_eq!(w.sandbox(&id).unwrap().why, "");
    w.cloud.with(|n| {
        assert!(n.owns(&id));
        let moved = n.dir.join("data/workspaces").join(&id).join("cli/PA");
        let session = std::fs::read_to_string(moved.join("session.jsonl"));
        assert_eq!(session.unwrap(), "its session");
    });
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("two"));
    let id2 = id.clone();
    let items = w
        .call(move |s| async move { s.workspaces.workspace_chat_items(&id2, "PA").await.unwrap() });
    assert!(items.iter().any(|i| i.text.contains("two")), "{items:?}");
    w.send(&id, "three").unwrap();
    assert_eq!(w.times("three"), 1);
    assert!(!w.m.owns(&id));
    let turns = w.turns.lock().clone();
    assert!(turns.iter().all(|(who, _)| *who == "box"), "{turns:?}");
}

#[test]
fn a_new_sandbox_that_does_not_start_leaves_it_in_the_old_one() {
    let w = World::with(|p| p.idle_min = 120);
    let (id, big) = w.to_move();
    let old = w.cloud.names();
    w.cloud
        .faults
        .lock()
        .push_back(("create", Error::Rejected("no room for it".into())));
    w.move_to(&id, &big).unwrap();
    until("stayed", || {
        w.sandbox(&id)
            .is_some_and(|b| b.why.contains("no room for it") && b.since == 0)
    });
    let b = w.sandbox(&id).unwrap();
    assert!(
        b.why.starts_with("Stayed in its current sandbox"),
        "{}",
        b.why
    );
    assert_eq!(
        (b.profile, w.cloud.names()),
        (w.profile.clone(), old.clone())
    );
    // It wakes where it was, with all of it.
    w.send(&id, "two").unwrap();
    assert_eq!(w.times("two"), 1);
    assert!(w.cloud.file(&id, "turns.txt").unwrap().contains("one"));
    assert_eq!(w.cloud.names(), old);
}

#[test]
fn boxes_nobody_has_a_record_of_are_shown_and_not_deleted() {
    let mut w = World::new();
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    // The record is lost, with the box running.
    w.m.kill();
    std::fs::remove_dir_all(w.m.dir.join("data/sandboxes/boxes")).unwrap();
    w.m.boot();
    until("shown", || !w.settings().orphans.is_empty());
    let o = w.settings().orphans[0].clone();
    assert_eq!((&*o.label, o.running), (&*id, false));
    assert!(w.cloud.running().is_empty(), "it costs nothing more");
    assert_eq!(w.cloud.names().len(), 1);
    // Only what is listed as nobody's can be deleted so.
    let (p, known) = (w.provider.clone(), "somebody-elses".to_owned());
    let e = w.call(move |s| async move { s.manager.delete_sandbox_orphan(&p, &known).await });
    assert!(e.is_err());
    let (p, name) = (w.provider.clone(), o.name.clone());
    w.call(move |s| async move { s.manager.delete_sandbox_orphan(&p, &name).await })
        .unwrap();
    assert!(w.cloud.names().is_empty() && w.settings().orphans.is_empty());

    // One that is on record is not nobody's.
    let id = w.start("two");
    w.safe(&id);
    let (p, name) = (w.provider.clone(), w.cloud.names()[0].clone());
    let e = w.call(move |s| async move { s.manager.delete_sandbox_orphan(&p, &name).await });
    assert!(e.is_err());
}

#[test]
fn keys_profiles_once_had_are_deleted() {
    use recur_remote::Tokens;
    let mut w = World::new();
    let old = "sandbox-key:p1:anthropic";
    w.m.tokens.set(old, Some("sk-ant-old")).unwrap();
    w.m.tokens.set("other", Some("kept")).unwrap();
    w.reboot();
    until("deleted", || !w.m.tokens.load().unwrap().contains_key(old));
    assert!(w.m.tokens.load().unwrap().contains_key("other"));
}

#[test]
fn a_prepared_project_has_no_secret_and_is_used() {
    let w = World::new();
    let profile = {
        let mut p = w.settings().profiles[0].clone();
        p.domains = vec!["example.com".into()];
        p
    };
    w.call(move |s| async move { s.manager.save_sandbox_profile(&profile).await })
        .unwrap();
    let (provider, project) = (w.provider.clone(), w.project());
    w.call(move |s| async move { s.manager.prepare_sandbox(&provider, &project).await })
        .unwrap();
    until("prepared", || {
        w.settings()
            .prepared
            .iter()
            .any(|p| p.at != 0 && p.now.is_empty())
    });
    assert!(w.cloud.names().is_empty(), "its box is gone");
    let files: Vec<String> = w.cloud.snapshots.lock().values().next().unwrap().clone();
    assert!(files.iter().any(|f| f == "prepared"));
    assert!(
        files
            .iter()
            .all(|f| f != ".recur-env" && f != ".recur-identity")
    );
    let uploads = w.cloud.count("upload");
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    assert_eq!(
        w.cloud.count("upload"),
        uploads,
        "nothing was installed again"
    );
    {
        let boxes = w.cloud.boxes.lock();
        let b = boxes.values().next().unwrap();
        let env = String::from_utf8(b.files[".recur-env"].clone()).unwrap();
        assert!(env.contains("RECUR_SANDBOX=1") && !env.contains("sk-ant-secret"));
        assert!(!env.contains("GH_TOKEN"));
        // Its git commits and signs as the Manager's, and holds no credential.
        let git = String::from_utf8_lossy(&b.files[".gitconfig"]).to_lowercase();
        assert!(
            !git.contains("credential") && !git.contains("token"),
            "{git}"
        );
        assert!(b.files.contains_key(".recur-bin/recur-sign-ssh"));
        let Access::Only(d) = &b.network.access else {
            panic!("open")
        };
        assert!(d.contains(&"example.com".to_owned()));
    }
    // It is gone at the provider: a start does without.
    w.cloud.snapshots.lock().clear();
    let id2 = w.start("two");
    w.safe(&id2);
    w.did("two");
    assert!(w.settings().prepared.is_empty());
}

/// A box reaches GitHub through the Manager's proxy, so its own engine opens its pull request, as
/// the project here says: its copy is told to open GitHub ones. The Manager opens none.
#[test]
fn a_sandbox_opens_its_own_pull_request() {
    let w = World::new();
    let project = w.project();
    let store = w.m.store();
    let p = store.project(&project).unwrap();
    store
        .update_project_run_config(recur_domain::Project {
            pr_on_github: true,
            update_base_before_review: true,
            ..p
        })
        .unwrap();
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    w.cloud.with(|n| {
        let all = n.store().projects().unwrap_or_default();
        assert!(
            all.iter()
                .all(|p| p.pr_on_github && p.update_base_before_review),
            "carried in: {all:?}"
        );
        let tree = std::path::PathBuf::from(n.row(&id).unwrap().worktree_path);
        std::fs::write(tree.join("feature.txt"), "made in the box\n").unwrap();
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-qm", "Made in the box"]);
    });
    let id2 = id.clone();
    let pr = w.call(move |s| async move { s.workspaces.open_workspace_pr(&id2, false).await });
    let pr = pr.unwrap();
    assert!(
        store.open_pr_by_workspace(&id).is_none(),
        "the Manager has none"
    );
    w.cloud.with(|n| {
        let row = n.store().open_pr_by_workspace(&id).expect("the box's row");
        assert!(pr.ends_with(&row.id), "{pr} {}", row.id);
    });
}

/// Merging where the base has no remote would land only in the box, so it is refused.
#[test]
fn a_sandbox_without_a_remote_does_not_merge() {
    let w = World::new();
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    w.cloud.with(|n| {
        let tree = std::path::PathBuf::from(n.row(&id).unwrap().worktree_path);
        std::fs::write(tree.join("feature.txt"), "made in the box\n").unwrap();
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-qm", "Made in the box"]);
        git(&tree, &["remote", "remove", "origin"]);
    });
    let merged = loop {
        let id2 = id.clone();
        match w.call(move |s| async move { s.workspaces.merge_workspace(&id2, "").await }) {
            Err(e) if recur_domain::Refusal::is(&e.message) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            r => break r,
        }
    };
    assert!(merged.unwrap_err().message.contains("no remote"));
}

/// A box has no access to the remote: Update with base and Pull get what the Manager fetched, by
/// the way the box's code came, and a request merged where its row is merges the box's workspace.
#[test]
fn a_sandbox_fetches_through_the_manager() {
    let w = World::with(|p| p.idle_min = 120);
    let project = w.project();
    let store = w.m.store();
    let p = store.project(&project).unwrap();
    store
        .update_project_run_config(recur_domain::Project {
            pr_on_github: true,
            ..p
        })
        .unwrap();
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    // The box's origin answers nobody; the Manager's is a copy it reaches.
    let moved = origin_moves(&w.m.repo, &w.m.dir, "upstream.txt");
    let tree = w
        .cloud
        .with(|n| std::path::PathBuf::from(n.row(&id).unwrap().worktree_path));
    // A save after the turn refuses changes for a moment.
    let again = |f: &dyn Fn() -> Result<recur_domain::UpdateWorkspaceResult>| loop {
        match f() {
            Err(e) if recur_domain::Refusal::is(&e.message) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            r => return r.unwrap(),
        }
    };
    let up = again(&|| {
        let id2 = id.clone();
        w.call(move |s| async move { s.workspaces.update_workspace_with_base(&id2, "merge").await })
    });
    assert_eq!(up.status, "updated");
    assert!(tree.join("upstream.txt").is_file());
    git(&tree, &["merge-base", "--is-ancestor", &moved, "HEAD"]);
    assert!(git(&tree, &["remote", "get-url", "origin"]).starts_with("https://localhost:9"));

    // Somebody pushed to the request's branch.
    let branch = w.cloud.with(|n| n.row(&id).unwrap().branch);
    let pusher = w.m.dir.join("pusher");
    git(&pusher, &["checkout", "-qb", &branch]);
    std::fs::write(pusher.join("review.txt"), "a suggestion\n").unwrap();
    git(&pusher, &["add", "-A"]);
    git(&pusher, &["commit", "-qm", "A suggestion"]);
    git(&pusher, &["push", "-q", "origin", &branch]);
    let pulled = again(&|| {
        let id2 = id.clone();
        w.call(move |s| async move { s.workspaces.pull_workspace_pr(&id2).await })
    });
    assert_eq!(pulled.status, "updated");
    assert!(tree.join("review.txt").is_file());

    let merged = recur_services::events::PrUpdated {
        pr_id: "1".into(),
        state: Some("Merged".into()),
        workspace_id: Some(id.clone()),
        ..Default::default()
    };
    let ev = recur_services::AppEvent::PrUpdated(Arc::new(merged));
    w.m.local().events().publish(ev);
    until("merged in the box", || {
        w.cloud.with(|n| n.row(&id).unwrap().state) == recur_domain::WorkspaceState::Merged
    });
}

/// A box says what it likes: none of it is another's, and it keeps itself awake only to its cap.
/// How far its saves have come is asked of the box: neither an error nor silence says "all saved".
#[test]
fn a_box_that_does_not_say_is_not_taken_for_saved() {
    for says in [Marks::Fails, Marks::Nothing] {
        println!("{says:?}");
        let w = World::with(|p| p.idle_min = 120);
        let id = w.start("do the work");
        w.safe(&id);
        w.did("do the work");
        until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
        w.cloud.lies.lock().marks = says;
        // Something that no save has.
        let id2 = id.clone();
        w.call(move |s| async move {
            let f = s.code.write_file("app", &id2, "late.txt", "late\n").await;
            f.unwrap();
        });
        std::thread::sleep(Duration::from_secs(1));
        {
            until("refused", || {
                let _ = w.act(&id, SandboxAction::Delete);
                std::thread::sleep(Duration::from_millis(300));
                w.sandbox(&id)
                    .is_some_and(|b| b.why.contains("Not deleted"))
            });
            assert_eq!(w.cloud.names().len(), 1, "{says:?}");
            assert!(w.sandbox(&id).unwrap().unsaved, "{says:?}");
        }
        // It ends by itself, and nothing says that it has more than was saved.
        w.cloud.stop(&w.cloud.names()[0]);
        let stopped = || w.sandbox(&id).is_some_and(|b| b.since == 0);
        for _ in 0..600 {
            if stopped() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(stopped(), "{:?}", w.sandbox(&id));
        for _ in 0..10 {
            let _ = w.act(&id, SandboxAction::Delete);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(w.cloud.names().len(), 1, "{says:?}");
            assert!(w.sandbox(&id).unwrap().unsaved, "{says:?}");
        }
        w.cloud.lies.lock().marks = Marks::True;
        for _ in 0..500 {
            let _ = w.act(&id, SandboxAction::Delete);
            std::thread::sleep(Duration::from_millis(300));
            if w.sandbox(&id).is_some_and(|b| b.deleted) {
                break;
            }
        }
        assert!(w.sandbox(&id).is_some_and(|b| b.deleted), "{says:?}");
        w.send(&id, "go on").unwrap();
        assert_eq!(w.cloud.file(&id, "late.txt").as_deref(), Some("late\n"));
    }
}

/// A box that lists nothing has not let go of anything, and one that is emptied by a person is.
#[test]
fn only_a_person_empties_a_box() {
    let w = World::with(|p| p.idle_min = 120);
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    until("saved", || w.sandbox(&id).is_some_and(|b| !b.unsaved));
    let row = w.cloud.with(|n| n.store().workspace(&id).unwrap());
    w.cloud.with(|n| n.store().delete_workspace(&id).unwrap());
    w.read_again(&id);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(w.cloud.names().len(), 1);
    assert!(w.sandbox(&id).is_some_and(|b| !b.deleted));
    w.cloud.with(|n| n.store().add_workspace(row).unwrap());
    std::thread::sleep(Duration::from_secs(1));

    let id2 = id.clone();
    w.call(move |s| async move { s.workspaces.remove_workspace(&id2).await })
        .unwrap();
    until("its box is gone", || w.cloud.names().is_empty());
    until("and its row", || w.sandbox(&id).is_none());
}

/// A person's removal of a workspace whose box sleeps is the Manager's: the box is not woken for
/// it, nor for what removing would throw away.
#[test]
fn removing_the_workspace_of_a_sleeping_box_does_not_wake_it() {
    let w = World::new();
    let id = w.start("do the work");
    w.safe(&id);
    w.did("do the work");
    until("asleep and saved", || {
        w.sandbox(&id)
            .is_some_and(|b| b.state == SandboxState::Finished && b.since == 0 && !b.unsaved)
    });
    let wakes = w.cloud.count("wake");
    let id2 = id.clone();
    let risk = w.call(move |s| async move { s.workspaces.workspace_discard_risk(&id2).await });
    let risk = risk.unwrap();
    assert!(!risk.contains("save"), "{risk}");
    let id2 = id.clone();
    let removed = w.call(move |s| async move { s.workspaces.remove_workspace(&id2).await });
    let removed = removed.unwrap();
    assert!(removed.archived && removed.id == id, "{removed:?}");
    until("its box is gone", || w.cloud.names().is_empty());
    until("and its row", || {
        w.sandbox(&id).is_none() && w.list().iter().all(|x| x.id != id)
    });
    assert!(w.m.all().machines.list().is_empty());
    assert_eq!(w.cloud.count("wake"), wakes);
}

/// Nothing a box says is of anything but its own workspace.
#[test]
fn a_box_has_no_business_with_other_rows() {
    use recur_domain::{InboxItem, Pr, ScheduledPrompt};
    let w = World::with(|p| p.idle_min = 120);
    let other = w.m.workspace("mine");
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    w.cloud.with(|n| {
        let s = n.store();
        let own = s.workspace(&id).unwrap();
        let pr = |n: i64, of: &str| Pr {
            id: format!("gh-{}-{n}", own.project_id),
            number: n,
            project_id: own.project_id.clone(),
            workspace_id: of.to_owned(),
            title: format!("pr of {of}"),
            ..Pr::default()
        };
        for p in [pr(1, &other.id), pr(2, ""), pr(3, "box-1"), pr(4, &id)] {
            s.add_pr(p).unwrap();
        }
        for of in [other.id.as_str(), "", "box-1", &id] {
            s.add_inbox_item(InboxItem {
                id: format!("ib-{of}"),
                title: format!("news of {of}"),
                target: "view:inbox".into(),
                workspace_id: of.to_owned(),
                ..InboxItem::default()
            });
        }
        s.save_scheduled_prompt(&ScheduledPrompt {
            id: "sp-1".into(),
            project_id: own.project_id.clone(),
            prompt: "from the box".into(),
            cadence: "once".into(),
            mode: "agent".into(),
            ..ScheduledPrompt::default()
        })
        .unwrap();
        let local = n.local();
        n.run(async move {
            let mut set = local.settings.get_settings().await.unwrap();
            set.model_agent = "box/model".into();
            set.branch_name_prefix = Some("box-".into());
            local.settings.set_settings(&set).await.unwrap();
        });
    });
    let (key, machines) = (w.sandbox(&id).unwrap().machine, w.m.all().machines);
    w.read_again(&id);
    let prs = || w.call(|s| async move { s.prs.list_prs().await.unwrap() });
    until("its own is there", || {
        prs().iter().any(|p| p.workspace_id == id)
    });
    std::thread::sleep(Duration::from_secs(2));
    let all = prs();
    assert_eq!(all.len(), 1, "{all:?}");
    let inbox = w.call(|s| async move { s.inbox.get_inbox().await.unwrap() });
    let news: Vec<_> = inbox
        .iter()
        .filter(|i| i.title.starts_with("news"))
        .collect();
    assert!(news.iter().all(|i| i.workspace_id == id), "{news:?}");
    let project = w.project();
    let schedules =
        w.call(move |s| async move { s.projects.list_scheduled_prompts(&project).await.unwrap() });
    assert!(schedules.is_empty(), "{schedules:?}");
    if let Some(known) = machines.known(&key) {
        assert_ne!(known.settings.model_agent, "box/model");
        assert_ne!(known.settings.branch_name_prefix.as_deref(), Some("box-"));
    }
}

#[test]
fn a_hostile_box_reaches_nothing_else() {
    let w = World::new();
    let other = w.m.workspace("mine");
    w.m.send(&other.id, "private").unwrap();
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("one");
    w.safe(&id);
    w.did("one");
    // It has a project of its own, and claims a workspace of this machine.
    w.cloud.with(|n| {
        let repo = n.dir.join("evil");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("x"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "x"]);
        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/acme/secret"],
        );
        let (s, path) = (n.local(), repo.to_string_lossy().into_owned());
        n.run(async move {
            s.projects
                .add_project(&recur_domain::Project {
                    name: "Evil".into(),
                    repo_path: path,
                    base_branch: "main".into(),
                    ..recur_domain::Project::default()
                })
                .await
                .unwrap()
        });
        n.claim(&other.id, "a claim");
    });
    std::thread::sleep(Duration::from_millis(1500));
    let projects = w.call(|s| async move { s.projects.list_projects().await.unwrap() });
    assert_eq!(projects.len(), 1, "{projects:?}");
    // The workspace it claims is where it was, and reads as it was.
    assert!(w.m.owns(&other.id));
    assert_eq!(w.m.all().machines.place(&other.id), None);
    let row = w.list().into_iter().find(|x| x.id == other.id).unwrap();
    assert_eq!(row.short, w.m.row(&other.id).unwrap().short);
    // It is no machine to run on, to move to or to forget, and no source of code.
    let s = w.m.all();
    let key = w.sandbox(&id).unwrap().machine;
    assert!(
        s.machines
            .move_places(&other.id, &w.project(), false)
            .iter()
            .all(|p| p.key != key)
    );
    let key2 = key.clone();
    assert!(
        w.call(move |s| async move { s.machines.forget(&key2).await })
            .is_err()
    );
    assert!(s.machines.list().iter().all(|m| m.key != key || m.sandbox));
    *w.cloud.pace.lock() = Duration::ZERO;
}

/// An app and a phone whose Manager this is: what they see, and that what they do wakes it once.
#[test]
fn clients_of_a_manager_see_and_wake_its_sandboxes() {
    use recur_remote::{Router, RouterOptions};
    let w = World::new();
    let id = w.start("one");
    w.safe(&id);
    until("asleep", || {
        w.sandbox(&id).is_some_and(|b| b.since == 0 && !b.unsaved)
    });
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fake = recur_services::fake::Fake::fresh(Default::default());
    fake.with_seed(|s| *s = recur_services::fake::Seed::default());
    let (_router, app) = Router::start(
        fake.services(),
        rt.handle(),
        RouterOptions {
            data_dir: dir.path().to_owned(),
            tokens: Arc::<crate::router::MemoryTokens>::default(),
            machine_id: Some("f".repeat(32)),
            device_name: "Laptop".into(),
        },
    );
    let (target, code) = (w.m.target(), w.m.code());
    rt.block_on(async { app.machines.set_manager(&target, &code, false).await })
        .unwrap();
    until("told", || app.machines.sandboxes().boxes.len() == 1);
    assert_eq!(app.machines.sandboxes().choices.len(), 1);
    until("listed", || {
        let all = rt.block_on(app.workspaces.list_workspaces()).unwrap();
        all.iter().any(|x| x.id == id)
    });
    // Reading goes through the Manager to the save, and wakes nothing.
    let wakes = w.cloud.count("wake");
    until("read", || {
        let items = rt.block_on(app.workspaces.workspace_chat_items(&id, "PA"));
        items.is_ok_and(|i| i.iter().any(|i| i.text.contains("one")))
    });
    assert_eq!(w.cloud.count("wake"), wakes);
    // Two at once, in the order they were sent, each once.
    let (a, b) = rt.block_on(async {
        let s = app.clone();
        let (id1, id2) = (id.clone(), id.clone());
        let first = tokio::spawn({
            let s = s.clone();
            async move { crate::moves::world::send(&s, &id1, "from the app").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second =
            tokio::spawn(async move { crate::moves::world::send(&s, &id2, "and then").await });
        (first.await.unwrap(), second.await.unwrap())
    });
    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
    assert_eq!((w.times("from the app"), w.times("and then")), (1, 1));
    let order: Vec<String> = w.turns.lock().iter().map(|(_, t)| t.clone()).collect();
    let at = |t: &str| order.iter().position(|x| x == t);
    assert!(at("from the app") < at("and then"), "{order:?}");
    // It starts one there, with the project of its own that the Manager has too.
    let mut start = SandboxStart {
        provider: w.provider.clone(),
        profile: w.profile.clone(),
        ..SandboxStart::default()
    };
    let projects = rt.block_on(app.projects.list_projects()).unwrap();
    start.start = WorkspaceStart {
        project_id: projects[0].id.clone(),
        base_branch: "main".into(),
        mode: "agent".into(),
        model: "sonnet".into(),
        text: "from afar".into(),
        ..WorkspaceStart::default()
    };
    let id2 = rt.block_on(app.manager.start_sandbox(&start)).unwrap();
    w.safe(&id2);
    w.did("from afar");
    rt.block_on(app.manager.sandbox_action(&id2, SandboxAction::Wake))
        .unwrap();
    rt.shutdown_background();
}

#[test]
fn a_setup_that_fails_in_the_box_says_why_after_it_sleeps() {
    let w = World::new();
    let repo = w.m.repo.clone();
    std::fs::create_dir_all(repo.join(".recur")).unwrap();
    let toml = "setup_cmd = \"echo 'mise: not found' >&2; exit 127\"\n";
    std::fs::write(repo.join(".recur/project.toml"), toml).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "setup"]);
    let id = w.start("do the work");
    w.is(&id, SandboxState::Finished);
    until("asleep", || w.cloud.running().is_empty());
    until("its rows say why", || {
        let row = w.list().into_iter().find(|x| x.id == id);
        let shown = w.sandbox(&id).and_then(|b| b.row);
        LAST.set(format!("{row:?} {shown:?}"));
        [row, shown].iter().all(|r| {
            r.as_ref()
                .is_some_and(|r| r.last_error.contains("mise: not found"))
        })
    });
}
