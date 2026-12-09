//! Random sequences of what people and accidents do to a sandbox, against what must hold: no box
//! that runs when nothing works, none deleted before its work is kept, a message sent once, never
//! two owners.
//!
//! `RECUR_SANDBOX_SEEDS=40 cargo nextest run -p recur-remote -E 'test(sandboxes::model)'`, or one
//! seed with `RECUR_SANDBOX_SEED=7`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use recur_runners::driver::{Error, State};
use recur_services::api::SandboxAction;

use super::World;
use crate::moves::liar::Marks;
use crate::moves::world::{Node, PATIENCE};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

struct Model {
    w: World,
    id: String,
    rng: Rng,
    log: Vec<String>,
    /// Work that was acknowledged.
    work: BTreeSet<String>,
    next: usize,
}

/// Every line of any file of any worktree below `dir`.
fn lines(dir: &Path, out: &mut BTreeSet<String>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if p.is_dir() {
            lines(&p, out);
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            out.extend(text.lines().map(str::to_owned));
        }
    }
}

impl Model {
    fn new(seed: u64) -> Self {
        let delete = seed.is_multiple_of(2);
        let w = World::with(|p| {
            p.delete_finished = delete;
            // It comes to its end, and is given more time.
            p.run_min = 60;
        });
        let id = w.start("first");
        w.safe(&id);
        w.did("first");
        Self {
            w,
            id,
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            log: vec![format!("seed {seed}, deletes {delete}")],
            work: BTreeSet::from(["first".to_owned()]),
            next: 0,
        }
    }

    fn note(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    fn fail(&self, what: &str) -> ! {
        panic!(
            "{what}\n{}\n{:?}\n{:?}",
            self.log.join("\n"),
            self.w.m.all().machines.moves(),
            self.w.sandbox(&self.id)
        );
    }

    fn token(&mut self) -> String {
        self.next += 1;
        format!("work-{}", self.next)
    }

    fn owners(&self) -> usize {
        let here = usize::from(self.w.m.owns(&self.id));
        let boxes = self.w.cloud.boxes.lock();
        let there = boxes.values().filter_map(|b| b.node.as_ref());
        here + there.filter(|n| n.owns(&self.id)).count()
    }

    fn step(&mut self) {
        let id = self.id.clone();
        let up = self.w.m.up();
        match self.rng.below(18) {
            0..=3 if up => self.send(),
            4 | 5 => {
                self.note(format!("manager up: {}", !up));
                match up {
                    true => self.w.m.kill(),
                    false => self.w.m.boot(),
                }
            }
            6 | 7 => {
                // A crash somewhere in what it does.
                let points = [
                    "sbx:saved",
                    "sbx:slept",
                    "sbx:wake",
                    "sbx:woken",
                    "sbx:kept",
                    "sbx:deleted",
                    "sbx:restored",
                    "sbx:created",
                    "sbx:asked",
                ];
                let p = points[self.rng.below(points.len())];
                self.note(format!("stops at {p}"));
                if up {
                    self.w.m.stop_at(p);
                }
            }
            8 | 9 if up => {
                let all = [
                    SandboxAction::Sleep,
                    SandboxAction::Wake,
                    SandboxAction::Keep,
                    SandboxAction::Delete,
                ];
                let a = all[self.rng.below(all.len())];
                let r = self.w.act(&id, a).map_err(|e| e.message);
                self.note(format!("{a:?}: {r:?}"));
            }
            10 => {
                // It ends by itself, perhaps in the middle of something.
                let running = self.w.cloud.running();
                if let Some(name) = running.first() {
                    self.note(format!("{name} stops"));
                    self.w.cloud.stop(name);
                }
            }
            11 => {
                let down = !self.w.cloud.down.load(Ordering::Relaxed);
                self.note(format!("provider down: {down}"));
                self.w.cloud.down.store(down, Ordering::Relaxed);
            }
            12 => {
                let ops = ["create", "wake", "sleep", "delete", "describe", "put"];
                let op = ops[self.rng.below(ops.len())];
                self.note(format!("{op} fails once"));
                let e = Error::transient("on purpose");
                self.w.cloud.faults.lock().push_back((op, e));
            }
            13 | 14 => self.edit(),
            15 if up => {
                let to = if self.w.m.owns(&id) {
                    format!("sandbox:{}/{}", self.w.provider, self.w.profile)
                } else {
                    String::new()
                };
                let id2 = id.clone();
                let r = self.w.call(move |s| async move {
                    let moved = s.manager.move_workspace(&id2, &to, true);
                    match tokio::time::timeout(Duration::from_secs(20), moved).await {
                        Ok(r) => r.map(drop).map_err(|e| e.message),
                        Err(_) => Err("it takes long".into()),
                    }
                });
                self.note(format!("move: {r:?}"));
            }
            16 => {
                let all = [Marks::True, Marks::Fails, Marks::Nothing];
                let says = all[self.rng.below(all.len())];
                self.note(format!("marks: {says:?}"));
                self.w.cloud.lies.lock().marks = says;
            }
            _ => std::thread::sleep(Duration::from_millis(self.rng.below(2500) as u64)),
        }
        std::thread::sleep(Duration::from_millis(self.rng.below(500) as u64));
        let owners = self.owners();
        if owners > 1 {
            self.fail(&format!("{owners} owners"));
        }
    }

    /// Sends from the Manager, and gives up after a while as a person does.
    fn send(&mut self) {
        let token = self.token();
        let (id, text) = (self.id.clone(), token.clone());
        let r = self.w.call(move |s| async move {
            let sent = crate::moves::world::send(&s, &id, &text);
            match tokio::time::timeout(Duration::from_secs(20), sent).await {
                Ok(r) => r.map_err(|e| e.message),
                Err(_) => Err("no answer yet".into()),
            }
        });
        let ran = r.is_ok() && self.w.times(&token) > 0;
        self.note(format!("send {token}: {ran} {r:?}"));
        if ran {
            self.work.insert(token);
        }
    }

    /// Somebody's hand in a box that runs.
    fn edit(&mut self) {
        let token = self.token();
        let boxes = self.w.cloud.boxes.lock();
        let node = boxes.values().find_map(|b| b.node.as_ref());
        let Some(n) = node.filter(|n| n.works(&self.id)) else {
            return;
        };
        let Some(tree) = n.row(&self.id).map(|w| w.worktree_path) else {
            return;
        };
        let wrote = std::fs::write(Path::new(&tree).join(&token), format!("{token}\n"));
        // Nothing else says that the files changed.
        let (s, id, file) = (n.local(), self.id.clone(), token.clone());
        let told = n.run(async move {
            s.code
                .write_file("app", &id, &file, &format!("{file}\n"))
                .await
                .is_ok()
        });
        let kept = wrote.is_ok() && told && n.works(&self.id);
        drop(boxes);
        self.note(format!("edit {token}: {kept}"));
        if kept {
            self.work.insert(token);
        }
    }

    fn wait(&self, what: &str, mut ok: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + PATIENCE * 2;
        while !ok(self) {
            if Instant::now() > end {
                self.fail(what);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn check(&mut self) {
        self.note("heal");
        self.w.cloud.down.store(false, Ordering::Relaxed);
        self.w.cloud.faults.lock().clear();
        self.w.cloud.lies.lock().marks = Marks::True;
        // Where it stopped, it stays stopped until it starts again.
        self.w.reboot();
        let id = self.id.clone();
        self.wait("it moves for ever", |m| {
            let all = m.w.m.all().machines.moves();
            all.iter().all(|x| x.workspace_id != id || x.over())
        });
        let id2 = id.clone();
        let _ = self
            .w
            .call(move |s| async move { s.manager.cancel_move(&id2).await });
        // It takes work, wherever it is.
        let token = self.token();
        let mut last = String::new();
        let end = Instant::now() + PATIENCE * 2;
        loop {
            let sent = self.w.send(&id, &token);
            if sent.is_ok() && self.w.times(&token) > 0 {
                break;
            }
            if let Err(e) = sent {
                last = e.message;
            }
            if self.w.times(&token) > 0 {
                break;
            }
            if Instant::now() > end {
                self.fail(&format!("it takes no work: {last}"));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        self.work.insert(token);
        // All that was acknowledged is in it.
        let all = {
            let mut out = BTreeSet::new();
            let here = |n: &Node, out: &mut BTreeSet<String>| {
                if let Some(w) = n.row(&id) {
                    lines(Path::new(&w.worktree_path), out);
                }
            };
            match self.w.m.owns(&id) {
                true => here(&self.w.m, &mut out),
                false => {
                    let boxes = self.w.cloud.boxes.lock();
                    for n in boxes.values().filter_map(|b| b.node.as_ref()) {
                        here(n, &mut out);
                    }
                }
            }
            out
        };
        let lost: Vec<_> = self.work.difference(&all).cloned().collect();
        if !lost.is_empty() {
            self.fail(&format!("lost {lost:?}"));
        }
        let turns = self.w.turns.lock().clone();
        for t in &self.work {
            let n = turns.iter().filter(|(_, x)| x == t).count();
            if n > 1 {
                self.fail(&format!("{t} ran {n} times"));
            }
        }
        // And nothing runs when nothing works.
        self.wait("it runs for ever", |m| m.w.cloud.running().is_empty());
        let asleep = |m: &Self| {
            let boxes = m.w.cloud.boxes.lock();
            boxes.len() <= 1 && boxes.values().all(|b| b.state == State::Asleep)
        };
        self.wait("boxes are left", asleep);
        if !self.w.settings().orphans.is_empty() {
            self.fail("a box nobody has a record of");
        }
        if self.owners() > 1 {
            self.fail("two owners");
        }
    }
}

fn run(seed: u64, rounds: usize) {
    let mut m = Model::new(seed);
    for _ in 0..rounds {
        for _ in 0..10 {
            m.step();
        }
        m.check();
    }
}

#[test]
fn whatever_happens_nothing_leaks_and_nothing_is_lost() {
    let var = |n: &str| std::env::var(n).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = var("RECUR_SANDBOX_SEED") {
        return run(seed, 3);
    }
    let long = var("RECUR_SANDBOX_SEEDS");
    let seeds: Vec<u64> = (1..=long.unwrap_or(4)).collect();
    let rounds = if long.is_some() { 2 } else { 1 };
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(seed) = seeds.get(i) else { return };
                    run(*seed, rounds);
                    eprintln!("seed {seed} holds");
                }
            });
        }
    });
}
