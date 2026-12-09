//! Random sequences of what people and accidents do, against what must hold: never two machines
//! that can run the workspace, never lost work, never a turn twice, always an owner in the end.
//!
//! `RECUR_MOVE_SEEDS=200 cargo nextest run -p recur-remote -E 'test(moves::model)'`, or one seed
//! with `RECUR_MOVE_SEED=7`.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use super::world::{Node, World, until};

const NAMES: [&str; 3] = ["manager", "alpha", "beta"];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn name(&mut self) -> &'static str {
        NAMES[self.below(3)]
    }
}

struct Model {
    w: World,
    id: String,
    rng: Rng,
    log: Vec<String>,
    /// Work that was acknowledged, by its token.
    work: BTreeSet<String>,
    next: usize,
    /// It was recovered, and a machine may not know yet.
    recovered: bool,
}

/// What came before, also when what is shared with other tests fails.
impl Drop for Model {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", self.log.join("\n"));
        }
    }
}

/// Every token in any file of any worktree on any machine.
fn found(w: &World) -> BTreeSet<String> {
    fn walk(dir: &Path, out: &mut BTreeSet<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                walk(&p, out);
            } else if let Ok(text) = std::fs::read_to_string(&p) {
                out.extend(text.lines().map(str::to_owned));
            }
        }
    }
    let mut out = BTreeSet::new();
    for n in w.nodes() {
        walk(&n.dir.join("worktrees"), &mut out);
    }
    out
}

impl Model {
    fn new(seed: u64) -> Self {
        let w = World::new();
        let start = NAMES[(seed % 3) as usize];
        let id = super::permanent(&w, start, "model");
        Self {
            w,
            id,
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            log: vec![format!("seed {seed}, starts on {start}")],
            work: BTreeSet::new(),
            next: 0,
            recovered: false,
        }
    }

    fn token(&mut self) -> String {
        self.next += 1;
        format!("work-{}", self.next)
    }

    fn owner(&self) -> Option<&Node> {
        self.w.nodes().into_iter().find(|n| n.owns(&self.id))
    }

    fn note(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    fn step(&mut self) {
        let id = self.id.clone();
        match self.rng.below(16) {
            0..=3 => {
                let (to, stop) = (self.rng.name(), self.rng.below(3) == 0);
                if self.w.m.up() {
                    let r = self.w.start(&id, to, stop).map(drop).map_err(|e| e.message);
                    self.note(format!("move to {to}: {r:?}"));
                }
            }
            4 => {
                if self.w.m.up() {
                    let r = self.w.cancel(&id).map_err(|e| e.message);
                    self.note(format!("cancel: {r:?}"));
                }
            }
            5 | 6 => {
                let who = self.rng.name();
                if self.w.node(who).up() {
                    self.note(format!("kill {who}"));
                    self.w.node_mut(who).kill();
                }
            }
            7 | 8 => {
                let who = self.rng.name();
                if !self.w.node(who).up() {
                    self.note(format!("boot {who}"));
                    self.w.node_mut(who).boot();
                }
            }
            9 => {
                let who = self.rng.name();
                let on = !self.w.node(who).linked();
                if who != "manager" && self.w.node(who).up() {
                    self.note(format!("link {who} {on}"));
                    self.w.node_mut(who).link(on);
                }
            }
            10 | 11 => self.edit(),
            12 | 13 => self.send(),
            14 => {
                let to = self.rng.name();
                if self.w.m.up() {
                    let r = self.w.recover(&id, to).map_err(|e| e.message);
                    self.recovered |= r.is_ok();
                    self.note(format!("recover at {to}: {r:?}"));
                }
            }
            _ => std::thread::sleep(Duration::from_millis(self.rng.below(1500) as u64)),
        }
        // Something happens between any two.
        std::thread::sleep(Duration::from_millis(self.rng.below(400) as u64));
        self.one_owner();
    }

    fn one_owner(&self) {
        let owners = self.w.owners(&self.id);
        assert!(
            owners.len() <= 1 || self.recovered,
            "two owners {owners:?}\n{}",
            self.log.join("\n")
        );
    }

    /// A person's hand, not through Recur.
    fn edit(&mut self) {
        let token = self.token();
        let Some(n) = self.owner() else { return };
        let Some(wt) = n.row(&self.id).map(|w| w.worktree_path) else {
            return;
        };
        let (name, file) = (n.name, Path::new(&wt).join(&token));
        let wrote = std::fs::write(&file, format!("{token}\n"));
        // It was still this machine's after it was written.
        let kept = wrote.is_ok() && self.w.node(name).owns(&self.id);
        self.note(format!("edit {token} on {name}: {kept}"));
        if kept {
            self.work.insert(token);
        }
    }

    fn send(&mut self) {
        let token = self.token();
        let Some(n) = self.owner() else { return };
        let (name, r) = (n.name, n.send(&self.id, &token));
        let ran = r.is_ok()
            && self
                .w
                .turns
                .lock()
                .iter()
                .any(|(at, t)| at == name && *t == token);
        self.note(format!("send {token} on {name}: {ran} {:?}", r.err()));
        if ran {
            self.work.insert(token);
        }
    }

    /// Everything is there and connected again, and nothing is under way.
    fn heal(&mut self) {
        self.note("heal");
        for n in NAMES {
            if !self.w.node(n).up() {
                self.w.node_mut(n).boot();
            }
            self.w.node_mut(n).link(true);
        }
        self.w.settled();
        let id = self.id.clone();
        let log = self.log.clone();
        let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.w.over(&id)));
        let Ok(failed) = said else {
            panic!(
                "it does not end: {:?}\n{}",
                self.w.moving(&id),
                log.join("\n")
            );
        };
        self.note(format!("over: {failed:?}"));
        if failed.is_some() {
            self.w.cancel(&id).expect("put away");
        }
    }

    fn check(&mut self) {
        let id = self.id.clone();
        let log = self.log.join("\n");
        let say = |what: String| format!("{what}\n{log}");
        let end = std::time::Instant::now() + super::world::PATIENCE;
        // A machine that was recovered from learns it when it is connected.
        while self.w.owners(&id).len() > 1 && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.recovered = false;
        let owners = self.w.owners(&id);
        assert_eq!(owners.len(), 1, "{}", say(format!("owners {owners:?}")));
        let at = owners[0];
        let works = || {
            let end = std::time::Instant::now() + super::world::PATIENCE;
            while !self.w.node(at).works(&id) && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            self.w.node(at).works(&id)
        };
        assert!(works(), "{}", say(format!("held on {at}")));
        // The Manager says the same, once.
        self.w.at(&id, at);
        let all = found(&self.w);
        let lost: Vec<_> = self.work.difference(&all).collect();
        assert!(lost.is_empty(), "{}", say(format!("lost {lost:?}")));
        let turns = self.w.turns.lock().clone();
        for (_, t) in &turns {
            let times = turns.iter().filter(|(_, x)| x == t).count();
            assert_eq!(
                times,
                1,
                "{}",
                say(format!("{t:?} ran {times} times: {turns:?}"))
            );
        }
        // What a lost machine has more is kept or discarded by a person, and then is not in the
        // way.
        let s = self.w.m.all();
        // One that is what was released goes by itself.
        let end = std::time::Instant::now() + Duration::from_secs(4);
        while s.machines.copies(&id).iter().any(|c| !c.lost) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        for c in s.machines.copies(&id) {
            let keep = self.rng.below(2) == 0;
            let (s, id2, key) = (s.clone(), id.clone(), c.machine.clone());
            let before = found(&self.w);
            let r = self
                .w
                .m
                .run(async move { s.machines.end_copy(&id2, &key, keep).await });
            self.note(format!("copy on {}: keep {keep}: {r:?}", c.machine));
            // It may have gone by itself just now, or be going.
            let went = |e: &recur_services::Error| {
                [
                    "this workspace was removed",
                    "this workspace is being removed",
                ]
                .contains(&e.message.as_str())
            };
            let ended = r.is_ok() || r.as_ref().is_err_and(went);
            assert!(ended, "{r:?}\n{}", self.log.join("\n"));
            let gone: BTreeSet<_> = before.difference(&found(&self.w)).cloned().collect();
            match keep {
                true => assert!(gone.is_empty(), "{gone:?}\n{}", self.log.join("\n")),
                // It was told: what was only there goes.
                false => self.work.retain(|t| !gone.contains(t)),
            }
        }
        // And it takes work where it is.
        until("free", || self.w.node(at).works(&id));
        let token = self.token();
        let sent = self.w.node(at).send(&id, &token);
        assert!(sent.is_ok(), "{}", say(format!("{sent:?}")));
        self.work.insert(token);
    }
}

impl Model {
    /// Deleted at any moment of a move: gone everywhere, or still there as it was.
    fn delete(&mut self) {
        let id = self.id.clone();
        let to = self.rng.name();
        let _ = self.w.start(&id, to, false);
        std::thread::sleep(Duration::from_millis(self.rng.below(3000) as u64));
        let (s, id2) = (self.w.m.all(), id.clone());
        let gone = self
            .w
            .m
            .run(async move { s.workspaces.delete_workspace(&id2).await });
        self.note(format!("delete on the way to {to}: {gone:?}"));
        if self.w.over(&id).is_some() {
            self.w.cancel(&id).expect("put away");
        }
        match gone {
            Err(_) => self.check(),
            Ok(()) => {
                until("gone", || self.w.owners(&id).is_empty());
                until("nothing left", || {
                    let incoming = |n: &Node| n.dir.join("data/incoming").join(&id).exists();
                    !self.w.nodes().into_iter().any(incoming)
                });
                let log = self.log.join("\n");
                assert!(self.w.owners(&id).is_empty(), "it is back\n{log}");
            }
        }
    }
}

fn run(seed: u64, rounds: usize, steps: usize) {
    let mut m = Model::new(seed);
    for _ in 0..rounds {
        for _ in 0..steps {
            m.step();
        }
        m.heal();
        m.check();
    }
    m.delete();
}

#[test]
fn whatever_happens_there_is_one_owner_and_nothing_is_lost() {
    let var = |n: &str| std::env::var(n).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = var("RECUR_MOVE_SEED") {
        return run(seed, 3, 12);
    }
    let long = var("RECUR_MOVE_SEEDS");
    let seeds: Vec<u64> = (1..=long.unwrap_or(4)).collect();
    let (rounds, at_once) = (if long.is_some() { 3 } else { 1 }, 4);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..at_once {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(seed) = seeds.get(i) else { return };
                    run(*seed, rounds, 12);
                    eprintln!("seed {seed} holds");
                }
            });
        }
    });
}
