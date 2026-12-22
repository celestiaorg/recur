//! Moving workspaces between machines, and recovering one whose machine is lost
//! (`docs/places.md`, Ownership and moving).
//!
//! One task per workspace. Its journal (`moves/<workspace>.json`) is on disk before each step, so
//! whatever dies, this process finishes the move or undoes it when it is back. Who has the
//! workspace is never this file's to say: the source's release decides, and asking it again
//! answers what was decided.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use recur_domain::{
    HOLD_NONE, HOLD_RELEASING, HOLD_WAITS, Place, SAVE_OLD, SAVE_PIECE, SaveManifest, SavePart,
    Workspace, WorkspaceRelease, is_permanent,
};
use recur_engine::saves::store::Saved;
use recur_services::api::{MoveStep, NEW_SANDBOX, ProjectInstall, WorkspaceMove};
use recur_services::events::MachinesChanged;
use recur_services::machines::MovePlace;
use recur_services::{AppEvent, Error, ErrorKind, Result, Services};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use super::Router;
use super::rows::Lists;
use super::saving::{AHEAD, TAKE_GONE};
use crate::protocol::line;

/// How long one call waits for a turn to end.
const TURN: Duration = Duration::from_secs(20);
/// How long a hold outlives this process.
const HOLD: Duration = Duration::from_secs(90);
const RENEW: Duration = Duration::from_secs(25);
/// What is tried again by itself when a machine answers with an error.
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(1);
/// How often a sandbox is woken for one move.
const WAKES: u32 = 2;
const MAX_PAUSE: Duration = Duration::from_secs(30);
const DAY: i64 = 86_400_000;
/// Of one save: while it is more, another is taken before the workspace is held.
const SMALL: i64 = 1 << 20;
const ROUNDS: u32 = 4;
/// How long a machine is asked what it has.
const ASK: Duration = Duration::from_secs(10);
/// Files that a person is asked about.
const MAX_FILES: usize = 500;
const MAX_FILE_NAME: usize = 1000;
/// A bump past owners this process does not know of.
const GENERATIONS: i64 = 64;

/// What was next when this was written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Step {
    /// The destination gets the project and the newest save. The source works.
    #[default]
    Prepare,
    /// The source is held, and the last difference goes over.
    Hold,
    /// The source is asked to let go.
    Release,
    /// It did, or it is lost: the destination is the owner.
    Activate,
    /// Undone. Shown until it is put away.
    Failed,
    /// Done, and a person may want files copied there.
    Arrived,
}

impl Step {
    fn over(self) -> bool {
        matches!(self, Step::Failed | Step::Arrived)
    }
}

/// `moves/<workspace>.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Journal {
    workspace: String,
    title: String,
    /// By key, this machine's own included.
    from: String,
    from_name: String,
    to: String,
    to_name: String,
    /// When a person asked for it, in Unix ms.
    began: i64,
    stop: bool,
    recover: bool,
    step: Step,
    generation: i64,
    digest: String,
    release: Option<WorkspaceRelease>,
    error: String,
    /// What of the code is on its way, so that a broken connection goes on with it.
    sending: Option<Sending>,
    /// What the project copies that the destination lacks, and the project there.
    files: Vec<String>,
    project: String,
}

/// A bundle of a save, for whoever has certain commits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Sending {
    number: i64,
    commits: String,
    bundle: Option<SavePart>,
}

/// What a move that is over left on a machine that was away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Left {
    workspace: String,
    place: String,
    /// The copy of a machine that let it go at this generation; else a hidden import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<i64>,
}

struct Job {
    journal: Journal,
    step: MoveStep,
    now: String,
    waits: String,
    /// The machine it waits for does not answer.
    stuck: bool,
    cancel: CancellationToken,
    /// Ends the task, whatever it does: another job takes its place.
    end: CancellationToken,
    ended: CancellationToken,
}

impl Job {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            step: MoveStep::Preparing,
            now: String::new(),
            waits: String::new(),
            stuck: false,
            cancel: CancellationToken::new(),
            end: CancellationToken::new(),
            ended: CancellationToken::new(),
        }
    }

    fn shown(&self) -> WorkspaceMove {
        let j = &self.journal;
        let step = match j.step {
            Step::Failed => MoveStep::Failed,
            Step::Arrived => MoveStep::Arrived,
            Step::Activate => MoveStep::Arriving,
            Step::Release => MoveStep::Handover,
            _ => self.step,
        };
        WorkspaceMove {
            workspace_id: j.workspace.clone(),
            title: line(&j.title),
            from: j.from.clone(),
            from_name: j.from_name.clone(),
            to: j.to.clone(),
            to_name: j.to_name.clone(),
            recover: j.recover,
            step,
            now: line(&self.now),
            waits: line(&self.waits),
            error: line(&j.error),
            files: j.files.clone(),
            can_cancel: matches!(j.step, Step::Prepare | Step::Hold),
            can_recover: self.can_recover(),
        }
    }

    /// The source's word is not to be had, or the destination does not take what it was given.
    fn can_recover(&self) -> bool {
        self.stuck && matches!(self.journal.step, Step::Release | Step::Activate)
    }
}

/// Why a step did not come to its end.
#[derive(Debug)]
enum Stop {
    Cancelled,
    /// A machine does not answer; it goes on when that does.
    Away(String),
    Failed(Error),
}

type Stepped<T> = std::result::Result<T, Stop>;

/// See the module.
pub(super) struct Mover {
    dir: PathBuf,
    jobs: Mutex<BTreeMap<String, Job>>,
    left: Mutex<Vec<Left>>,
    /// What is being cleared now: no move of the workspace starts there meanwhile.
    clearing: Mutex<Vec<(String, String)>>,
    /// What begins now: one move of a workspace at a time.
    starting: Mutex<BTreeSet<String>>,
    /// The Manager's.
    told: Mutex<Vec<WorkspaceMove>>,
    /// How often a source did not let go.
    tried: Mutex<BTreeMap<String, u32>>,
    /// Files change one at a time, also when who asked for it is gone.
    writing: Arc<tokio::sync::Mutex<()>>,
    router: Weak<Router>,
}

/// The one that begins a move of a workspace.
struct Starting<'a>(&'a Mover, String);

impl<'a> Starting<'a> {
    fn of(m: &'a Mover, id: &str) -> Option<Self> {
        let first = m.starting.lock().insert(id.to_owned());
        first.then(|| Self(m, id.to_owned()))
    }
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.0.starting.lock().remove(&self.1);
    }
}

/// On disk when it returns.
pub(super) fn write_durable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    recur_engine::saves::private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    std::fs::File::open(dir)?.sync_all()
}

/// A permanent id is one file name.
pub(super) fn movable_id(id: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    is_permanent(id) && !id.starts_with('.') && id.chars().all(plain)
}

impl Mover {
    pub fn new(data_dir: &Path, router: Weak<Router>) -> Self {
        Self {
            dir: data_dir.join("moves"),
            jobs: Mutex::default(),
            left: Mutex::default(),
            clearing: Mutex::default(),
            starting: Mutex::default(),
            told: Mutex::default(),
            tried: Mutex::default(),
            writing: Arc::default(),
            router,
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn left_file(&self) -> PathBuf {
        self.dir.join("left")
    }

    fn read(&self) -> (Vec<Journal>, Vec<Left>) {
        let mut journals = Vec::new();
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let read = std::fs::read(&path).map_err(Error::from_display);
            match read.and_then(|b| serde_json::from_slice(&b).map_err(Error::from_display)) {
                Ok(j) => journals.push(j),
                Err(e) => tracing::error!("{}: {e}", path.display()),
            }
        }
        let left = std::fs::read(self.left_file()).ok();
        let left = left.and_then(|b| serde_json::from_slice(&b).ok());
        (journals, left.unwrap_or_default())
    }

    /// The moves this process runs, then its Manager's.
    pub fn moves(&self) -> Vec<WorkspaceMove> {
        let jobs = self.jobs.lock();
        let mut out: Vec<WorkspaceMove> = jobs.values().map(Job::shown).collect();
        let theirs = self.told.lock().clone();
        out.extend(
            theirs
                .into_iter()
                .filter(|m| !jobs.contains_key(&m.workspace_id)),
        );
        out
    }

    /// The Manager says what it moves.
    pub fn told(&self, moves: &[WorkspaceMove]) {
        let changed = {
            let mut told = self.told.lock();
            let changed = *told != moves;
            *told = moves.to_vec();
            changed
        };
        if changed && let Some(r) = self.router.upgrade() {
            r.publish_moves();
        }
    }

    fn journal(&self, id: &str) -> Stepped<Journal> {
        let jobs = self.jobs.lock();
        let job = jobs.get(id).ok_or(Stop::Cancelled)?;
        Ok(job.journal.clone())
    }

    fn say(&self, id: &str, f: impl FnOnce(&mut Job)) {
        let changed = {
            let mut jobs = self.jobs.lock();
            let Some(job) = jobs.get_mut(id) else { return };
            let before = job.shown();
            f(job);
            job.shown() != before
        };
        if changed && let Some(r) = self.router.upgrade() {
            r.publish_moves();
        }
    }

    fn step(&self, id: &str, step: MoveStep, now: impl Into<String>) {
        self.say(id, |job| {
            job.step = step;
            job.now = now.into();
            job.waits.clear();
            job.stuck = false;
        });
    }

    /// Writes the journal, then takes it over. Cancelled when that came first.
    async fn write(
        &self,
        id: &str,
        cancellable: bool,
        f: impl FnOnce(&mut Journal),
    ) -> Stepped<()> {
        let (mut next, cancel, end) = {
            let jobs = self.jobs.lock();
            let job = jobs.get(id).ok_or(Stop::Cancelled)?;
            (job.journal.clone(), job.cancel.clone(), job.end.clone())
        };
        f(&mut next);
        if end.is_cancelled() || cancellable && cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        self.put(&next).await.map_err(Stop::Failed)?;
        let mut jobs = self.jobs.lock();
        let job = jobs.get_mut(id).ok_or(Stop::Cancelled)?;
        job.journal = next;
        // Asked for between the two: what is on disk is undone as after a crash.
        if cancellable && job.cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(())
    }

    async fn put(&self, j: &Journal) -> Result<()> {
        let (path, json) = (self.file(&j.workspace), serde_json::to_vec(j));
        let json = json.map_err(Error::from_display)?;
        let one = Arc::clone(&self.writing).lock_owned().await;
        let written = tokio::task::spawn_blocking(move || {
            let _one = one;
            write_durable(&path, &json)
        });
        written
            .await
            .map_err(Error::from_display)?
            .map_err(Error::from_display)
    }

    /// The job is over, and so is its journal.
    async fn drop_job(&self, id: &str) {
        let path = self.file(id);
        let one = Arc::clone(&self.writing).lock_owned().await;
        let _ = tokio::task::spawn_blocking(move || {
            let _one = one;
            std::fs::remove_file(path)
        })
        .await;
        self.jobs.lock().remove(id);
        if let Some(r) = self.router.upgrade() {
            r.publish_moves();
            r.nudge_boxes();
        }
    }

    /// Adds to what is left behind, and takes out what matches `gone`.
    async fn leave(&self, add: Option<Left>, gone: impl Fn(&Left) -> bool) {
        {
            let mut left = self.left.lock();
            let before = left.clone();
            left.retain(|l| !gone(l));
            if let Some(l) = add
                && !left.contains(&l)
            {
                left.push(l);
            }
            if *left == before {
                return;
            }
        }
        self.write_left().await;
    }

    fn asked_file(&self) -> PathBuf {
        self.dir.join("asked")
    }

    fn all_asked(&self) -> Vec<(String, String)> {
        let read = std::fs::read(self.asked_file()).ok();
        let read = read.and_then(|b| serde_json::from_slice(&b).ok());
        read.unwrap_or_default()
    }

    /// Whether a person was asked about a machine's files of a project.
    fn asked(&self, machine: &str, project: &str) -> bool {
        let all = self.all_asked();
        all.iter().any(|(m, p)| m == machine && p == project)
    }

    async fn answer(&self, machine: &str, project: &str) {
        let _one = Arc::clone(&self.writing).lock_owned().await;
        let mut all = self.all_asked();
        all.push((machine.to_owned(), project.to_owned()));
        let path = self.asked_file();
        let written = tokio::task::spawn_blocking(move || {
            serde_json::to_vec(&all)
                .map_err(std::io::Error::other)
                .and_then(|j| write_durable(&path, &j))
        });
        if let Ok(Err(e)) = written.await {
            tracing::error!("moves: {e}");
        }
    }

    async fn write_left(&self) {
        let one = Arc::clone(&self.writing).lock_owned().await;
        let json = serde_json::to_vec(&*self.left.lock());
        let path = self.left_file();
        let written = tokio::task::spawn_blocking(move || {
            let _one = one;
            json.map_err(std::io::Error::other)
                .and_then(|j| write_durable(&path, &j))
        });
        if let Ok(Err(e)) = written.await {
            tracing::error!("moves: {e}");
        }
    }
}

// ---- starting, ending ----

impl Router {
    /// Goes on with what a process before this one began.
    pub(super) fn load_moves(self: &Arc<Self>) {
        let (journals, left) = self.mover.read();
        *self.mover.left.lock() = left;
        for j in journals.into_iter().filter(|j| movable_id(&j.workspace)) {
            let id = j.workspace.clone();
            let over = j.step.over();
            // Of a backup, or of days ago: nobody asks for it now.
            let age = crate::devices::now_ms() - j.began;
            let old = j.step == Step::Prepare && j.began > 0 && age > DAY;
            self.mover
                .jobs
                .lock()
                .insert(id.clone(), Job::new(j.clone()));
            if old {
                let me = Arc::clone(self);
                self.handle.spawn(async move {
                    let e = "The move was requested over a day ago and never started. The workspace hasn't moved; move it again.";
                    me.undo(&j, Some(Error::new(e))).await;
                });
            } else if !over {
                self.run_job(id);
            }
        }
        let me = Arc::clone(self);
        self.handle.spawn(async move {
            let mut changed = me.managed_watch();
            let me = Arc::downgrade(&me);
            loop {
                let Some(r) = me.upgrade() else { return };
                r.sweep_left().await;
                drop(r);
                let again = tokio::time::sleep(MAX_PAUSE);
                tokio::select! {
                    c = changed.changed() => if c.is_err() { return },
                    () = again => {}
                }
                changed.mark_unchanged();
                tokio::time::sleep(PAUSE).await;
            }
        });
    }

    fn run_job(self: &Arc<Self>, id: String) {
        let (end, ended) = {
            let jobs = self.mover.jobs.lock();
            let Some(job) = jobs.get(&id) else { return };
            (job.end.clone(), job.ended.clone())
        };
        let me = Arc::clone(self);
        self.handle.spawn(async move {
            tokio::select! {
                () = end.cancelled() => {}
                () = me.job(&id) => {}
            }
            ended.cancel();
        });
    }

    pub(super) fn publish_moves(&self) {
        self.managed_changed();
        self.publish(AppEvent::MachinesChanged(MachinesChanged {
            moves: true,
            ..Default::default()
        }));
    }

    /// The moves, with this machine's key as what it is to its views.
    pub(super) fn shown_moves(&self) -> Vec<WorkspaceMove> {
        let own = self.own_key();
        let mut all = self.mover.moves();
        for m in &mut all {
            for key in [&mut m.from, &mut m.to] {
                if Some(&*key) == own.as_ref() {
                    key.clear();
                }
            }
        }
        all
    }

    /// The key of a machine by what its views call it: this one's is empty.
    pub(super) fn full_key(&self, machine: &str) -> Result<String> {
        match machine {
            "" => self
                .own_key()
                .ok_or_else(|| Error::new("this machine has no id yet")),
            key => Ok(key.to_owned()),
        }
    }

    pub(super) fn name_of(&self, key: &str) -> String {
        match self.remote(key) {
            Some(r) => r.saved.lock().name.clone(),
            None if self.own_key().as_deref() == Some(key) => self.opts.device_name.clone(),
            None => key.to_owned(),
        }
    }

    /// Whether this process reaches a machine without its Manager.
    pub(super) fn reaches(&self, key: &str) -> bool {
        self.own_key().as_deref() == Some(key) || self.remote(key).is_some_and(|r| !r.via_manager())
    }

    /// Whether the Manager reaches a machine: its own, one it lists, and this one while it is
    /// offered.
    fn manager_reaches(&self, key: &str) -> bool {
        let Some(manager) = self.the_manager() else {
            return false;
        };
        if self.own_key().as_deref() == Some(key) {
            return manager.offer;
        }
        manager.key == key || self.remote(key).is_some_and(|r| r.via_manager())
    }

    /// The Manager, when a move between these is for it to run; otherwise it is this process's.
    /// The Manager goes first: it is there when this process is not.
    fn mover_of(&self, from: &str, to: &str) -> Result<Option<Services>> {
        let both = |f: &dyn Fn(&str) -> bool| f(from) && f(to);
        if both(&|k| self.manager_reaches(k)) {
            return self.at_manager();
        }
        if both(&|k| self.reaches(k)) {
            return Ok(None);
        }
        let name = self.the_manager().map(|m| self.name_of(&m.key));
        Err(Error::new(match name {
            Some(n) if [from, to].contains(&self.own_key().unwrap_or_default().as_str()) => {
                format!("{n} isn't allowed to use this machine. Allow it in Settings > Machines.")
            }
            Some(n) => format!("{n} doesn't manage both machines. Add them on {n}."),
            None => "That machine was removed.".into(),
        }))
    }

    pub(super) async fn start_move(
        self: Arc<Self>,
        workspace: String,
        machine: String,
        stop: bool,
    ) -> Result<String> {
        let to = self.full_key(&machine)?;
        // A client may know of it before its machine said so here.
        for _ in 0..50 {
            if !is_permanent(&workspace) || self.seats.claimed(&workspace) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let from = self.full_key(&self.place_of(&workspace).unwrap_or_default())?;
        if from == to {
            return Err(Error::new("The workspace is already on that machine."));
        }
        let manager = self.mover_of(&from, &to)?;
        if manager.is_none() && self.leaves_deleted_box(&from) {
            // Its box is gone, and its save is all of it.
            Arc::clone(&self)
                .recover(workspace.clone(), machine)
                .await?;
            return Ok(workspace);
        }
        self.wake_to_leave(&from).await?;
        let there = self.of(&from)?;
        let id = match is_permanent(&workspace) {
            true => workspace,
            false => {
                let w = there.saves.make_permanent(&workspace).await?;
                // Who follows it must know where it is before it is moved.
                match self.remote(&from) {
                    Some(r) => {
                        r.fetch(&there, Lists::WORKSPACES).await;
                        r.announce(true, false);
                    }
                    None => drop(self.local_workspaces().await),
                }
                w.id
            }
        };
        if let Some(s) = manager {
            return s.manager.move_workspace(&id, &to, stop).await;
        }
        // As it was last listed: the move finds out the rest, and shows itself at once.
        let row = match self.remote(&from) {
            Some(r) => {
                let rows = r.rows.lock();
                rows.workspaces.iter().find(|w| w.id == id).cloned()
            }
            None => Some(there.workspaces.get_workspace(&id).await?),
        };
        if row.as_ref().is_some_and(|w| w.released.is_some()) {
            return Err(Error::new("That machine only has a copy of the workspace."));
        }
        let title = row.as_ref().map(title).unwrap_or_default();
        let place = self.place_of(&id);
        self.begin(Journal {
            title,
            from_name: self.name_of(&from),
            to_name: self.name_of(&to),
            workspace: id.clone(),
            from,
            to,
            stop,
            ..Journal::default()
        })
        .await?;
        self.move_children(&id, &place, &machine, stop).await;
        Ok(id)
    }

    /// Its children go where their parent goes, each by itself.
    async fn move_children(
        self: &Arc<Self>,
        parent: &str,
        place: &Option<String>,
        machine: &str,
        stop: bool,
    ) {
        let all = self.services().workspaces.list_workspaces().await;
        let children = all.unwrap_or_default().into_iter().filter(|w| {
            w.parent_id == parent
                && !w.archived
                && !w.worktree_path.is_empty()
                && self.place_of(&w.id) == *place
        });
        for c in children {
            let next =
                Box::pin(Arc::clone(self).start_move(c.id.clone(), machine.to_owned(), stop));
            if let Err(e) = next.await {
                tracing::info!("{} stays: {}", c.id, e.message);
            }
        }
    }

    /// Writes the journal and starts the task.
    async fn begin(self: &Arc<Self>, j: Journal) -> Result<()> {
        let j = Journal {
            began: crate::devices::now_ms(),
            ..j
        };
        if !movable_id(&j.workspace) {
            return Err(Error::new("This workspace can't be moved."));
        }
        let id = j.workspace.clone();
        let already = || Error::new("This workspace is already being moved.");
        let _one = Starting::of(&self.mover, &id).ok_or_else(already)?;
        let here = |l: &Left| l.workspace == id && l.place == j.to;
        for n in 0.. {
            {
                // Nothing is cleared there from here on.
                let mut left = self.mover.left.lock();
                let clearing = self.mover.clearing.lock();
                if !clearing.iter().any(|(w, p)| *w == id && *p == j.to) {
                    left.retain(|l| !here(l));
                    break;
                }
            }
            if n > 100 {
                return Err(Error::new(
                    "An earlier move is still being cleaned up on that machine. Try again in a moment.",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let old = {
            let mut jobs = self.mover.jobs.lock();
            match jobs.get(&j.workspace) {
                None => None,
                Some(old) if old.journal.step.over() => None,
                Some(old) if j.recover && old.can_recover() => {
                    old.end.cancel();
                    Some((old.journal.clone(), old.ended.clone()))
                }
                Some(_) => return Err(already()),
            }
            .inspect(|_| {
                jobs.remove(&j.workspace);
            })
        };
        if let Some((old, ended)) = old {
            ended.cancelled().await;
            // What the move that cannot end left on both sides.
            let import = Left {
                workspace: id.clone(),
                place: old.to.clone(),
                generation: None,
            };
            let copy = Left {
                place: old.from.clone(),
                generation: old.release.as_ref().map(|r| r.generation),
                ..import.clone()
            };
            if old.to != j.to {
                self.mover.leave(Some(import), |_| false).await;
            }
            if copy.generation.is_some() && old.from != j.to {
                self.mover.leave(Some(copy), |_| false).await;
            }
        }
        self.mover.put(&j).await?;
        self.mover.write_left().await;
        self.mover.jobs.lock().insert(id.clone(), Job::new(j));
        self.run_job(id);
        self.publish_moves();
        Ok(())
    }

    /// A move as its clients see it.
    pub(super) fn move_shown(&self, id: &str) -> Option<WorkspaceMove> {
        let jobs = self.mover.jobs.lock();
        jobs.get(id).map(Job::shown)
    }

    pub(super) fn mover_has(&self, id: &str) -> bool {
        self.mover.jobs.lock().contains_key(id)
    }

    pub(super) async fn cancel_move(&self, id: &str) -> Result<()> {
        let step = {
            let jobs = self.mover.jobs.lock();
            let job = jobs.get(id);
            if let Some(job) = job
                && matches!(job.journal.step, Step::Prepare | Step::Hold)
            {
                job.cancel.cancel();
            }
            job.map(|j| j.journal.step)
        };
        match step {
            None => match self.at_manager()? {
                Some(s) => s.manager.cancel_move(id).await,
                None => Ok(()),
            },
            Some(Step::Prepare | Step::Hold) => Ok(()),
            Some(Step::Release | Step::Activate) => Err(Error::new(
                "The source machine may have already released it, so the move was completed instead.",
            )),
            Some(Step::Failed) => {
                self.mover.drop_job(id).await;
                Ok(())
            }
            Some(Step::Arrived) => match self.mover.journal(id) {
                Ok(j) => self.answered(&j).await,
                Err(_) => Ok(()),
            },
        }
    }

    /// Where a workspace of a project can go from here, and why not.
    pub(super) fn places_to_move(&self, id: &str, project: &str) -> Vec<MovePlace> {
        let from = self.place_of(id);
        let Ok(from_key) = self.full_key(from.as_deref().unwrap_or_default()) else {
            return Vec::new();
        };
        let has = self.project_places(project);
        let machines = self
            .remotes()
            .into_iter()
            .filter(|r| !r.is_sandbox())
            .map(|r| Some(r.key.clone()));
        let all = std::iter::once(None).chain(machines);
        let all = all.filter(|key| *key != from);
        all.map(|key| {
            let full = self.full_key(key.as_deref().unwrap_or_default());
            let full = full.unwrap_or_default();
            let remote = key.as_deref().and_then(|k| self.remote(k));
            let why_not = match self.mover_of(&from_key, &full) {
                _ if remote.as_ref().is_some_and(|r| !r.connected()) => "Offline".to_owned(),
                Err(e) => e.message,
                Ok(_) => String::new(),
            };
            MovePlace {
                there: has.iter().any(|(k, _)| *k == key),
                name: match &remote {
                    Some(r) => r.saved.lock().name.clone(),
                    None => "This machine".into(),
                },
                key: key.unwrap_or_default(),
                why_not,
            }
        })
        .chain(self.sandboxes_to_move_to(from.as_deref()))
        .collect()
    }

    /// A new sandbox of any provider and profile but those of the one it is in.
    fn sandboxes_to_move_to(&self, from: Option<&str>) -> Vec<MovePlace> {
        let view = self.boxes.view();
        let now = view.boxes.iter().find(|b| from == Some(&*b.machine));
        let now = now.map(|b| (b.provider.clone(), b.profile.clone()));
        let choices = view.choices.into_iter();
        choices
            .filter(|c| now != Some((c.provider.clone(), c.profile.clone())))
            .map(|c| MovePlace {
                key: c.place(),
                name: format!("New sandbox: {}", c.label()),
                there: true,
                why_not: c.why_not,
            })
            .collect()
    }

    /// Where a workspace whose machine is away can go on from its save.
    pub(super) fn places_to_recover(&self, id: &str, project: &str) -> Vec<MovePlace> {
        let here = matches!(self.saves_at(id), Ok(None));
        let own = self.own_key().unwrap_or_default();
        let mut all = self.places_to_move(id, project);
        all.retain(|p| !p.key.starts_with(NEW_SANDBOX));
        for p in &mut all {
            let full = if p.key.is_empty() { &own } else { &p.key };
            let reached = match here {
                true => self.reaches(full),
                false => self.manager_reaches(full),
            };
            let offline = p.why_not == "Offline";
            p.why_not = match (offline, reached) {
                (true, _) => "Offline".into(),
                (_, true) => String::new(),
                _ => "The machine that stores its backups can't reach this one.".into(),
            };
        }
        all
    }

    /// Whether a workspace is on its way, so that nothing of its saves may go.
    pub(super) fn is_moving(&self, id: &str) -> bool {
        let jobs = self.mover.jobs.lock();
        jobs.get(id).is_some_and(|j| !j.journal.step.over())
    }

    // ---- recover ----

    /// The Manager, when it is the one that keeps a workspace's saves: it has its machine, or
    /// this process never took any.
    pub(super) fn saves_at(&self, id: &str) -> Result<Option<Services>> {
        let place = self.place_of(id).or_else(|| self.own_key());
        let its = place.is_some_and(|key| self.manager_reaches(&key));
        match !its && self.saver.keeps(id) {
            true => Ok(None),
            false => self.at_manager(),
        }
    }

    pub(super) async fn recover(self: Arc<Self>, id: String, machine: String) -> Result<()> {
        let to = self.full_key(&machine)?;
        if let Some(s) = self.saves_at(&id)? {
            return s.manager.recover_workspace(&id, &to).await;
        }
        let at = self.seats.owner(&id);
        let stuck = {
            let jobs = self.mover.jobs.lock();
            jobs.get(&id).filter(|j| j.can_recover()).map(|j| {
                let r = j.journal.release.as_ref();
                (
                    j.journal.clone(),
                    r.map_or(j.journal.generation, |r| r.generation),
                )
            })
        };
        if stuck.is_none() {
            if at.as_ref() == Some(&to) {
                return Err(Error::new("That's the machine that's offline."));
            }
            let away = match &at {
                Some(key) if self.is_box(key) => self.box_is_over(key).await?,
                Some(key) => self.remote(key).is_none_or(|r| !r.connected()),
                None => !self.seats.claimed(&id) || !self.seats.lists(None, &id),
            };
            if !away {
                return Err(Error::new(
                    "Its machine is online. Move the workspace instead.",
                ));
            }
        }
        self.ask_who_has_it().await;
        let claims = self.conflicts().into_iter();
        let claims = claims.filter(|c| c.workspace == id && self.reachable(&c.claimant));
        if let Some(c) = claims.into_iter().next() {
            return Err(Error::new(format!(
                "{} also claims this workspace. Pick one in Settings > Machines first.",
                self.name_of(&c.claimant)
            )));
        }
        let saved = self
            .saver
            .store()?
            .newest(&id)
            .map_err(Error::from_display)?;
        let saved = saved.ok_or_else(|| Error::new("No backup of this workspace."))?;
        // Also one against the record: this process may be older than what it says.
        let known = self.seats.generation(&id);
        let after = stuck.as_ref().map_or(0, |(_, g)| *g);
        let boxed = at.clone().filter(|key| stuck.is_none() && self.is_box(key));
        let from = match (&stuck, at) {
            (Some((j, _)), _) => j.from.clone(),
            (None, Some(key)) => key,
            (None, None) => saved.repo.split('/').next().unwrap_or_default().to_owned(),
        };
        self.begin(Journal {
            title: saved.manifest.title.clone(),
            from_name: self.name_of(&from),
            to_name: self.name_of(&to),
            workspace: id,
            from,
            to,
            recover: true,
            generation: saved.manifest.generation.max(known).max(after) + 1,
            digest: saved.manifest.digest,
            ..Journal::default()
        })
        .await?;
        match boxed {
            Some(key) => self.leave_box(&key).await,
            None => Ok(()),
        }
    }

    /// What the machines that can be reached have now: one that was just connected may not have
    /// said so.
    async fn ask_who_has_it(&self) {
        let asked = self
            .remotes()
            .into_iter()
            .filter(|r| r.connected())
            .map(|r| async move {
                if let Ok(s) = r.services() {
                    let _ = tokio::time::timeout(ASK, r.fetch(&s, Lists::WORKSPACES)).await;
                }
            });
        futures::future::join_all(asked).await;
    }

    /// Makes a workspace from its newest save at a machine, as the owner of `generation` or of the
    /// next one nobody had. Answers it as it is there, also when that was done before.
    pub async fn restore_workspace(
        &self,
        id: &str,
        to: &str,
        generation: i64,
        told: &(dyn Fn(String) + Sync),
    ) -> Result<(Workspace, i64)> {
        if let Some(w) = self.restored(id, to, generation).await? {
            return Ok((w.clone(), w.generation));
        }
        let digest = self.prepare_restore(id, to, told).await?;
        let mut release = WorkspaceRelease {
            workspace_id: id.to_owned(),
            generation,
            to: Place {
                name: self.name_of(to),
                machine: to.to_owned(),
            },
            digest,
            recovered: true,
        };
        let there = self.of(to)?;
        loop {
            match there.saves.activate(&release).await {
                Ok(w) => return Ok((w, release.generation)),
                // It had an owner after the one this process knows of.
                Err(e)
                    if recur_domain::generation_over(&e.message)
                        && release.generation < generation + GENERATIONS =>
                {
                    release.generation += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The workspace, when a machine has it already: by a try before this one, or because it was
    /// the last owner after all.
    async fn restored(&self, id: &str, to: &str, generation: i64) -> Result<Option<Workspace>> {
        match self.of(to)?.workspaces.get_workspace(id).await {
            Ok(w) => {
                let its = generation - 1..=generation + GENERATIONS;
                Ok(Some(w).filter(|w| w.released.is_none() && its.contains(&w.generation)))
            }
            Err(e) if e.kind == ErrorKind::Unreached => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Has a machine ready to go on from the newest save, whose digest it answers.
    async fn prepare_restore(
        &self,
        id: &str,
        to: &str,
        told: &(dyn Fn(String) + Sync),
    ) -> Result<String> {
        let store = self.saver.store()?;
        let saved = store.newest(id).map_err(Error::from_display)?;
        let saved = saved.ok_or_else(|| Error::new("No backup of this workspace."))?;
        let there = self.of(to)?;
        self.clear_copy(id, to).await?;
        told("Setting up project there".into());
        let project = self.saved_project(id, to, &saved).await?;
        self.send(to, &project, &saved, &mut None, &|n, of| {
            told(format!("Sending it{}", percent(n, of)));
        })
        .await?;
        told("Setting up there".into());
        there.saves.prepare_import(id).await?;
        Ok(saved.manifest.digest)
    }

    /// The project of a save at a machine, which gets it when it lacks it: as any does, or from
    /// what was saved when nothing else has it.
    async fn saved_project(&self, id: &str, to: &str, saved: &Saved) -> Result<String> {
        let machine = if self.remote(to).is_some() { to } else { "" };
        let install = self.saver.project(id).unwrap_or_default();
        let key = match install.link.is_empty() {
            false => install.link.clone(),
            true => recur_git::join_key(&install.remote).unwrap_or_default(),
        };
        let shown = match key.is_empty() {
            true => self.repo_project(&saved.repo),
            false => {
                let all = self.projects_list_projects().await?;
                let found = all.into_iter().find(|p| p.join_key == key);
                found
                    .map(|p| p.id)
                    .or_else(|| self.repo_project(&saved.repo))
            }
        };
        let mut why = match &shown {
            None => Error::new("No connected machine has this project."),
            Some(p) => match self.ensure_project(machine, p).await {
                Ok(p) => return Ok(p),
                Err(e) if e.kind == ErrorKind::Unreached => return Err(e),
                Err(e) => e,
            },
        };
        let there = self.of(to)?;
        if !install.remote.is_empty() {
            match there.projects.install_project(&install).await {
                Ok(p) => return self.installed(machine, p).await,
                Err(e) if e.kind == ErrorKind::Unreached => return Err(e),
                Err(e) => why = e,
            }
        }
        if install.name.is_empty() {
            return Err(why);
        }
        let store = self.saver.store()?;
        let made = store
            .project_bundle(saved)
            .await
            .map_err(Error::from_display)?;
        let Some(part) = made else { return Err(why) };
        let mut at = 0;
        while at < part.size {
            let data = store.read_part(&part.sha256, at).await;
            let data = data.map_err(Error::from_display)?;
            let now = there.projects.put_project_bundle(&part, at, &data).await?;
            if now <= at {
                return Err(Error::new("code transfer failed"));
            }
            at = now;
        }
        let install = ProjectInstall {
            bundle: Some(part),
            ..install
        };
        let p = there.projects.install_project(&install).await?;
        self.installed(machine, p).await
    }

    /// The project a save was taken of, as this router shows it.
    pub(super) fn repo_project(&self, repo: &str) -> Option<String> {
        let (place, own) = repo.split_once('/')?;
        match self.remote(place) {
            Some(r) => {
                let shown = r.place.project(own);
                let rows = r.rows.lock();
                rows.projects.iter().any(|p| p.id == shown).then_some(shown)
            }
            None => (self.own_key().as_deref() == Some(place)).then(|| own.to_owned()),
        }
    }

    // ---- the task ----

    async fn job(self: &Arc<Self>, id: &str) {
        let mut tries = 0;
        let mut wakes = 0;
        let mut last = Step::Failed;
        loop {
            let Ok(j) = self.mover.journal(id) else {
                return;
            };
            if j.step != last {
                last = j.step;
                tries = 0;
            }
            let cancel = match self.mover.jobs.lock().get(id) {
                Some(job) => job.cancel.clone(),
                None => return,
            };
            let done = match j.step {
                Step::Prepare | Step::Hold => tokio::select! {
                    () = cancel.cancelled() => Err(Stop::Cancelled),
                    r = self.before_release(&j) => r,
                },
                Step::Release => self.release(&j).await,
                Step::Activate => match self.activate(&j).await {
                    Ok(()) => return,
                    Err(e) => Err(e),
                },
                Step::Failed | Step::Arrived => return,
            };
            let decided = matches!(j.step, Step::Release | Step::Activate);
            match done {
                Ok(()) => {}
                Err(Stop::Cancelled) if decided => return,
                Err(Stop::Cancelled) => return self.undo(&j, None).await,
                Err(Stop::Away(place)) => {
                    self.let_go_of(&j).await;
                    let name = self.name_of(&place);
                    self.mover.say(id, |job| {
                        job.waits = format!("{name} to be back");
                        job.stuck = true;
                        if job.step == MoveStep::Handover && job.journal.step == Step::Prepare {
                            job.step = MoveStep::Preparing;
                        }
                    });
                    tries = 0;
                    // A sandbox that stopped meanwhile does not come back by itself.
                    let wake = async {
                        loop {
                            if !self.boxed_asleep(&place) {
                                tokio::time::sleep(PAUSE).await;
                                continue;
                            }
                            if wakes == WAKES {
                                // One that never lets go would run for as long as the move waits.
                                self.mover.say(id, |job| {
                                    job.waits = format!(
                                        "you: {name} was woken twice and went back to sleep. Wake it or cancel the move"
                                    );
                                });
                                return std::future::pending().await;
                            }
                            wakes += 1;
                            if let Err(e) = self.wake_to_leave(&place).await {
                                tracing::info!("move of {id}: {}", e.message);
                            }
                            tokio::time::sleep(PAUSE).await;
                        }
                    };
                    tokio::select! {
                        () = self.until_back(&place, &cancel, decided) => {}
                        () = wake => {}
                    }
                    self.mover.say(id, |job| {
                        job.waits.clear();
                        job.stuck = false;
                    });
                }
                Err(Stop::Failed(e)) => {
                    tracing::info!("move of {id}: {:?}: {}", j.step, e.message);
                    tries += 1;
                    if decided {
                        self.mover.say(id, |job| {
                            job.waits = format!("another try. {}", e.message);
                            job.stuck = tries > 1;
                        });
                        tokio::time::sleep((PAUSE * tries).min(MAX_PAUSE)).await;
                        continue;
                    }
                    self.let_go_of(&j).await;
                    if tries >= TRIES || !self.again(&e) {
                        return self.undo(&j, Some(e)).await;
                    }
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(PAUSE * tries) => {}
                    }
                }
            }
        }
    }

    /// Whether the same call may have another answer in a moment.
    fn again(&self, e: &Error) -> bool {
        [SAVE_OLD, HOLD_NONE, TAKE_GONE].contains(&e.message.as_str())
    }

    /// Back to work at the source, whatever comes.
    async fn let_go_of(&self, j: &Journal) {
        if j.recover || !matches!(j.step, Step::Prepare | Step::Hold) {
            return;
        }
        if self.reachable(&j.from)
            && let Ok(s) = self.of(&j.from)
        {
            let _ = s.saves.unquiesce(&j.workspace).await;
        }
        if j.step == Step::Hold {
            let _ = self
                .mover
                .write(&j.workspace, false, |j| j.step = Step::Prepare)
                .await;
        }
    }

    fn reachable(&self, key: &str) -> bool {
        self.own_key().as_deref() == Some(key) || self.remote(key).is_some_and(|r| r.connected())
    }

    async fn until_back(&self, place: &str, cancel: &CancellationToken, decided: bool) {
        let mut changed = self.managed_watch();
        // An error on a connection that is there is tried again too.
        tokio::time::sleep(PAUSE).await;
        loop {
            if self.reachable(place) || (!decided && cancel.is_cancelled()) {
                return;
            }
            tokio::select! {
                () = cancel.cancelled(), if !decided => return,
                _ = changed.changed() => {}
                () = tokio::time::sleep(MAX_PAUSE) => {}
            }
        }
    }

    /// What a machine answered, as what it means for the move.
    fn answer<T>(&self, place: &str, r: Result<T>) -> Stepped<T> {
        r.map_err(
            |e| match e.kind == ErrorKind::Unreached || !self.reachable(place) {
                true => Stop::Away(place.to_owned()),
                false => Stop::Failed(e),
            },
        )
    }

    fn machine(&self, place: &str) -> Stepped<Services> {
        if !self.reachable(place) {
            return Err(match self.remote(place).is_some() {
                true => Stop::Away(place.to_owned()),
                false => Stop::Failed(Error::new("That machine was removed.")),
            });
        }
        self.of(place).map_err(Stop::Failed)
    }

    async fn before_release(self: &Arc<Self>, j: &Journal) -> Stepped<()> {
        let id = j.workspace.as_str();
        if j.recover {
            self.machine(&j.to)?;
            let say = |now: String| self.mover.step(id, MoveStep::Preparing, now);
            let there = self.restored(id, &j.to, j.generation).await;
            if self.answer(&j.to, there)?.is_none() {
                let prepared = self.prepare_restore(id, &j.to, &say).await;
                self.answer(&j.to, prepared)?;
            }
            return self
                .mover
                .write(id, true, |j| j.step = Step::Activate)
                .await;
        }
        let from = self.machine(&j.from)?;
        self.machine(&j.to)?;
        let say = |now: String| self.mover.step(id, MoveStep::Preparing, now);
        say(String::new());
        self.fault("move:start").await;
        // After a start not every list is here yet, and they say what the project is called.
        for key in [&j.from, &j.to] {
            if let Some(r) = self.remote(key)
                && let Ok(s) = r.services()
            {
                r.fetch(&s, Lists::PROJECTS).await;
            }
        }
        let listed = self.projects_list_projects().await;
        listed.map_err(Stop::Failed)?;
        let w = self.answer(&j.from, from.workspaces.get_workspace(id).await)?;
        if let Some(r) = &w.released {
            let e = format!("The workspace is now on {}.", r.to.name);
            return Err(Stop::Failed(Error::new(e)));
        }
        if w.run_started && !w.loop_id.is_empty() {
            let there = self.machine(&j.to)?.bundle.list_loops().await;
            let there = self.answer(&j.to, there)?;
            if there.iter().all(|l| l.id != w.loop_id) {
                let e = format!(
                    "{} doesn't have this workspace's workflow ({}). Install its bundle there first.",
                    j.to_name, w.loop_id
                );
                return Err(Stop::Failed(Error::new(e)));
            }
        }
        self.clear_copy(id, &j.to).await.map_err(|e| match e.kind {
            ErrorKind::Unreached => Stop::Away(j.to.clone()),
            _ => Stop::Failed(e),
        })?;
        let project = self.project_at(j, &w).await?;
        self.fault("move:project").await;
        let mut rounds = 0;
        loop {
            let (m, bytes) = self.carry_over(j, &project, &say).await?;
            rounds += 1;
            self.fault("move:carried").await;
            if bytes <= SMALL || rounds >= ROUNDS {
                tracing::debug!("{id}: {} after {rounds} rounds", m.digest);
                break;
            }
        }
        self.mover.write(id, true, |j| j.step = Step::Hold).await?;

        let turn = || {
            self.mover
                .step(id, MoveStep::Turn, "Waiting for the turn to end")
        };
        let mut stop = j.stop;
        let wait = |s: bool, wait: Duration| {
            let (wait, hold) = (wait.as_millis() as i64, HOLD.as_millis() as i64);
            from.saves.quiesce(id, s, wait, hold)
        };
        let mut first = Duration::from_millis(300);
        loop {
            match wait(stop, first).await {
                Ok(()) => break,
                Err(e) if e.message == HOLD_WAITS => turn(),
                Err(e) => return self.answer(&j.from, Err(e)),
            }
            stop = false;
            first = TURN;
        }
        let say = |now: String| self.mover.step(id, MoveStep::Handover, now);
        say("Handing it over".into());
        self.fault("move:held").await;
        let done = CancellationToken::new();
        let renew = async {
            loop {
                tokio::select! {
                    () = done.cancelled() => return,
                    () = tokio::time::sleep(RENEW) => {}
                }
                // One that is asked for is waited for: it must not come after the release.
                let _ = wait(false, Duration::ZERO).await;
            }
        };
        let carry = async {
            let carried = self.carry_over(j, &project, &say).await;
            done.cancel();
            carried
        };
        let (carried, ()) = futures::join!(carry, renew);
        let (m, _) = carried?;
        self.fault("move:final").await;
        self.mover
            .write(id, true, |j| {
                j.step = Step::Release;
                j.generation = m.generation + 1;
                j.digest = m.digest;
                j.sending = None;
            })
            .await
    }

    /// Takes the newest save and prepares it at the destination. Answers how much that was.
    async fn carry_over(
        self: &Arc<Self>,
        j: &Journal,
        project: &str,
        say: &(dyn Fn(String) + Sync),
    ) -> Stepped<(SaveManifest, i64)> {
        let id = j.workspace.as_str();
        let bytes = std::sync::atomic::AtomicI64::new(0);
        let told = |n: i64, of: i64| {
            bytes.store(of, std::sync::atomic::Ordering::Relaxed);
            say(format!("Reading it{}", percent(n, of)));
        };
        let saved = self.saver.pull(self, &j.from, id, Some(&told)).await;
        let saved = self.answer(&j.from, saved)?;
        self.saver.took(&j.from, id, saved.clone()).await;
        let m = saved.manifest.clone();
        if !m.skipped.is_empty() {
            let left: Vec<String> = m
                .skipped
                .iter()
                .take(5)
                .map(|s| format!("{} ({})", s.path, s.reason))
                .collect();
            let more = m.skipped.len().saturating_sub(left.len());
            let more = match more {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            let e = format!(
                "Can't move these files: {}{more}. Commit, ignore or remove them first.",
                left.join(", ")
            );
            return Err(Stop::Failed(Error::new(e)));
        }
        self.fault("move:pulled").await;
        let mut sending = self.mover.journal(id)?.sending;
        let sent = self
            .send(&j.to, project, &saved, &mut sending, &|n, of| {
                say(format!("Sending it{}", percent(n, of)));
            })
            .await;
        if self.mover.journal(id)?.sending != sending {
            self.mover
                .write(id, true, |j| j.sending = sending.clone())
                .await?;
        }
        self.answer(&j.to, sent)?;
        self.fault("move:sent").await;
        let there = self.machine(&j.to)?;
        say("Setting up there".into());
        // What it says is about itself.
        let prepared = there.saves.prepare_import(id).await;
        let prepared = prepared.map_err(|e| Error {
            message: format!("{} says: {}", j.to_name, e.message),
            kind: e.kind,
        });
        self.answer(&j.to, prepared)?;
        Ok((m, bytes.load(std::sync::atomic::Ordering::Relaxed)))
    }

    /// Sends what of a save a machine lacks. `sending` is the bundle that was on its way before.
    async fn send(
        &self,
        to: &str,
        project: &str,
        saved: &Saved,
        sending: &mut Option<Sending>,
        told: &(dyn Fn(i64, i64) + Sync),
    ) -> Result<()> {
        let (store, there) = (self.saver.store()?, self.of(to)?);
        let begun = there.saves.begin_import(project, &saved.manifest).await?;
        let mut commits = begun.commits.clone();
        commits.sort();
        let commits_of = recur_base::hex(Sha256::digest(commits.join("\n")));
        let kept = sending.take().filter(|s| {
            s.number == saved.number
                && s.commits == commits_of
                && s.bundle.as_ref().is_none_or(|b| store.has_bundle(b))
        });
        let m = match kept {
            Some(s) => {
                let mut m = saved.manifest.clone();
                m.code.bundle = s.bundle;
                m
            }
            None => store
                .for_import(saved, &begun.commits)
                .await
                .map_err(Error::from_display)?,
        };
        *sending = Some(Sending {
            number: saved.number,
            commits: commits_of,
            bundle: m.code.bundle.clone(),
        });
        let begun = there.saves.begin_import(project, &m).await?;
        let parts = || m.parts.iter().chain(&m.code.bundle);
        let mut missing = begun.missing;
        // Of this save only, whatever is asked for.
        missing.retain_mut(|p| match parts().find(|of| of.sha256 == p.sha256) {
            None => false,
            Some(of) => {
                (p.size, p.received) = (of.size, p.received.clamp(0, of.size));
                true
            }
        });
        let of: i64 = missing.iter().map(|p| p.size - p.received).sum();
        let mut come = 0;
        for p in missing {
            let mut at = p.received;
            let mut stuck = 0;
            while at < p.size {
                let pieces = (0..AHEAD).map(|n| at + n * SAVE_PIECE as i64);
                let pieces = pieces.filter(|at| *at < p.size).map(|at| {
                    let (store, there) = (&store, &there);
                    let (id, sha) = (&m.workspace_id, &p.sha256);
                    async move {
                        let data = store.read_part(sha, at).await;
                        let data = data.map_err(Error::from_display)?;
                        there.saves.put_save_part(id, sha, at, &data).await
                    }
                });
                let now = futures::future::try_join_all(pieces).await?;
                let now = now.into_iter().max().unwrap_or(at);
                stuck = if now > at { 0 } else { stuck + 1 };
                if stuck > 3 {
                    return Err(Error::new("backup transfer stalled"));
                }
                at = now;
                told(come + at - p.received, of);
            }
            come += p.size - p.received;
        }
        store.drop_bundle(&m);
        Ok(())
    }

    /// An older copy at the destination goes, when all of it is in the workspace.
    async fn clear_copy(&self, id: &str, at: &str) -> Result<()> {
        let there = self.of(at)?;
        let w = match there.workspaces.get_workspace(id).await {
            Ok(w) => w,
            Err(e) if e.kind == ErrorKind::Unreached => return Err(e),
            Err(_) => return Ok(()),
        };
        let name = self.name_of(at);
        if w.released.is_none() {
            return Err(Error::new(format!("{name} has the workspace already.")));
        }
        let gone = there.saves.discard_copy(id, w.generation, false, false);
        gone.await.map(drop).map_err(|e| match e.kind {
            ErrorKind::Unreached => e,
            _ => Error::new(format!(
                "{name} still has a copy: {}. Keep it as a separate workspace or discard it first.",
                e.message
            )),
        })
    }

    async fn project_at(&self, j: &Journal, w: &Workspace) -> Stepped<String> {
        let machine = match self.remote(&j.to) {
            Some(r) => r.key.clone(),
            None => String::new(),
        };
        if !self
            .project_places(&w.project_id)
            .iter()
            .any(|(p, _)| p.as_deref().unwrap_or_default() == machine)
        {
            self.mover.step(
                &j.workspace,
                MoveStep::Preparing,
                "Setting up project there",
            );
        }
        // The workspace's own code is on the machine it leaves, whoever else has the project.
        let from = self
            .remote(&j.from)
            .map(|r| r.key.clone())
            .unwrap_or_default();
        let ensured = self
            .ensure_project_from(&machine, &w.project_id, Some(&from))
            .await;
        ensured.map_err(|e| {
            // It copies from the source, or from any that has it.
            let away = [&j.to, &j.from].into_iter().find(|k| !self.reachable(k));
            match away {
                Some(k) => Stop::Away(k.clone()),
                None => Stop::Failed(Error::new(format!(
                    "Couldn't set up the project on {}: {}",
                    j.to_name, e.message
                ))),
            }
        })
    }

    /// Asks the source to let go, until it is known whether it did.
    async fn release(&self, j: &Journal) -> Stepped<()> {
        let id = j.workspace.as_str();
        self.fault("move:release").await;
        let from = self.machine(&j.from)?;
        let to = Place {
            machine: j.to.clone(),
            name: j.to_name.clone(),
        };
        let ask = || from.saves.release(id, &to, j.generation, &j.digest);
        let mut unheld = false;
        loop {
            match ask().await {
                Ok(r) => {
                    self.fault("move:released").await;
                    // What it says beyond what was asked is not its to say.
                    let r = WorkspaceRelease {
                        workspace_id: id.to_owned(),
                        generation: j.generation,
                        to,
                        digest: r.digest,
                        recovered: false,
                    };
                    return self
                        .mover
                        .write(id, false, |j| {
                            j.step = Step::Activate;
                            j.release = Some(r);
                        })
                        .await;
                }
                Err(e) if e.kind == ErrorKind::Unreached || !self.reachable(&j.from) => {
                    return Err(Stop::Away(j.from.clone()));
                }
                Err(e) if e.message == HOLD_RELEASING => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) if unheld && e.message == HOLD_NONE => {
                    // Nothing of an earlier ask can come true any more.
                    return self.kept(j, e).await;
                }
                Err(e) if !unheld => {
                    tracing::info!("{id}: {}", e.message);
                    self.mover
                        .say(id, |job| job.journal.error.clone_from(&e.message));
                    self.answer(&j.from, from.saves.unquiesce(id).await)?;
                    unheld = true;
                }
                // It went somewhere else, by another's hand, or is gone.
                Err(e) => return self.undo_decided(j, e).await,
            }
        }
    }

    /// The source did not let go, and will not: the move begins again, or is off.
    async fn kept(&self, j: &Journal, e: Error) -> Stepped<()> {
        let id = j.workspace.as_str();
        let why = {
            let mut jobs = self.mover.jobs.lock();
            let job = jobs.get_mut(id).ok_or(Stop::Cancelled)?;
            std::mem::take(&mut job.journal.error)
        };
        let again = [SAVE_OLD, HOLD_NONE, ""].contains(&why.as_str());
        let tries = {
            let mut tried = self.mover.tried.lock();
            let n = tried.entry(id.to_owned()).or_default();
            *n += 1;
            *n
        };
        if again && tries <= TRIES {
            return self
                .mover
                .write(id, false, |j| j.step = Step::Prepare)
                .await;
        }
        let why = match why.as_str() {
            SAVE_OLD => {
                "Workspace files keep changing. Stop whatever is writing to them, then move it again."
            }
            "" => e.message.as_str(),
            why => why,
        };
        self.undo_decided(j, Error::new(why)).await
    }

    /// The move is off after the source was asked: what is written first lets it be undone.
    async fn undo_decided(&self, j: &Journal, e: Error) -> Stepped<()> {
        self.undo(j, Some(e)).await;
        Err(Stop::Cancelled)
    }

    async fn activate(self: &Arc<Self>, j: &Journal) -> Stepped<()> {
        let id = j.workspace.as_str();
        self.mover.say(id, |job| {
            job.step = MoveStep::Arriving;
            job.now = match job.journal.recover {
                true => String::new(),
                false => "Starting there".into(),
            };
        });
        self.fault("move:activate").await;
        let there = self.machine(&j.to)?;
        let generation = match (&j.release, j.recover) {
            (Some(r), false) => {
                self.activate_released(j, &there, r).await?;
                r.generation
            }
            _ => {
                let say = |now: String| self.mover.step(id, MoveStep::Arriving, now);
                let made = self.restore_workspace(id, &j.to, j.generation, &say).await;
                self.answer(&j.to, made)?.1
            }
        };
        self.fault("move:activated").await;
        let placed = self.place_workspace(id, &j.to, generation).await;
        placed.map_err(Stop::Failed)?;
        self.saver.moved(id, &j.to).await;
        if !j.recover {
            let copy = Left {
                workspace: id.to_owned(),
                place: j.from.clone(),
                generation: Some(generation),
            };
            self.mover.leave(Some(copy), |_| false).await;
        }
        for key in [&j.from, &j.to] {
            match self.remote(key) {
                Some(r) if r.connected() => {
                    if let Ok(s) = r.services() {
                        r.fetch(&s, Lists::WORKSPACES).await;
                    }
                }
                Some(_) => {}
                // What it let go of is not this machine's, before its copy goes.
                None => drop(self.local_workspaces().await),
            }
        }
        self.mover.tried.lock().remove(id);
        let offer = match j.recover {
            true => None,
            false => self.missing_files(j).await,
        };
        match offer {
            None => self.mover.drop_job(id).await,
            Some((project, files)) => {
                let arrived = self.mover.write(id, false, |j| {
                    j.step = Step::Arrived;
                    (j.project, j.files) = (project, files);
                    j.sending = None;
                });
                if arrived.await.is_err() {
                    self.mover.drop_job(id).await;
                }
                self.publish_moves();
            }
        }
        self.sweep_left().await;
        Ok(())
    }

    // ---- files the project copies ----

    /// What the project copies at the source and lacks at the destination, unless a person was
    /// asked about that machine before.
    async fn missing_files(&self, j: &Journal) -> Option<(String, Vec<String>)> {
        let (from, to) = (self.of(&j.from).ok()?, self.of(&j.to).ok()?);
        let there = to.workspaces.get_workspace(&j.workspace).await.ok()?;
        // The source's copy says whose files these are: the destination could name any project.
        let project = there.project_id;
        if self.copy_project(j).await? != project || self.mover.asked(&j.to, &project) {
            return None;
        }
        let here = self.project_of(&j.from, &project)?;
        let all = from.projects.list_copied_files(&here).await.ok()?;
        if all.is_empty() {
            return None;
        }
        let missing = to
            .projects
            .missing_copied_files(&project, &all)
            .await
            .ok()?;
        // All of them are shown.
        let few = missing.len() <= MAX_FILES && missing.iter().all(|f| f.len() <= MAX_FILE_NAME);
        (few && !missing.is_empty()).then_some((project, missing))
    }

    /// The project of the workspace a move leaves.
    async fn copy_project(&self, j: &Journal) -> Option<String> {
        match self.remote(&j.from) {
            Some(r) => {
                let rows = r.rows.lock();
                let w = rows.workspaces.iter().find(|w| w.id == j.workspace);
                Some(w?.project_id.clone())
            }
            None => {
                let w = self.local.workspaces.get_workspace(&j.workspace).await;
                Some(w.ok()?.project_id)
            }
        }
    }

    /// What a machine's own services take for a project as it is shown.
    fn project_of(&self, key: &str, project: &str) -> Option<String> {
        let own = self.own_key();
        let places = self.project_places(project);
        let found = places
            .into_iter()
            .find(|(k, _)| k.as_deref().or(own.as_deref()) == Some(key))?;
        Some(match self.remote(key) {
            Some(_) => project.to_owned(),
            None => found.1,
        })
    }

    /// A person's yes: nothing of these goes anywhere before. They pass through this process and
    /// are not kept.
    pub(super) async fn copy_missing(&self, id: &str) -> Result<()> {
        let j = match self.mover.journal(id) {
            Ok(j) if j.step == Step::Arrived => j,
            _ => {
                return match self.at_manager()? {
                    Some(s) => s.manager.copy_missing_files(id).await,
                    None => Err(Error::new("There is nothing to copy.")),
                };
            }
        };
        let (from, to) = (self.of(&j.from)?, self.of(&j.to)?);
        let here = self
            .project_of(&j.from, &j.project)
            .ok_or_else(|| Error::new(format!("{} does not have the project.", j.from_name)))?;
        for path in &j.files {
            let data = from.projects.read_copied_file(&here, path).await?;
            let put = to.projects.put_copied_file(&j.project, path, &data).await;
            if let Err(e) = put {
                // A try before this one put it there.
                let left = to
                    .projects
                    .missing_copied_files(&j.project, std::slice::from_ref(path));
                if !left.await?.is_empty() {
                    return Err(e);
                }
            }
        }
        to.projects.copy_files_into(id).await?;
        self.answered(&j).await
    }

    async fn answered(&self, j: &Journal) -> Result<()> {
        self.mover.answer(&j.to, &j.project).await;
        self.mover.drop_job(&j.workspace).await;
        Ok(())
    }

    async fn activate_released(
        &self,
        j: &Journal,
        there: &Services,
        r: &WorkspaceRelease,
    ) -> Stepped<()> {
        let id = j.workspace.as_str();
        let why = match there.saves.activate(r).await {
            Ok(_) => return Ok(()),
            Err(e) => match self.answer::<()>(&j.to, Err(e)) {
                Err(Stop::Failed(e)) => e,
                other => return other,
            },
        };
        // Perhaps what was prepared is gone. The save it was prepared from is here.
        tracing::warn!("{id}: {}", why.message);
        let newest = self
            .saver
            .store()
            .and_then(|s| s.newest(id).map_err(Error::from_display));
        let saved = newest.map_err(Stop::Failed)?;
        let Some(saved) = saved.filter(|s| s.manifest.digest == r.digest) else {
            return Err(Stop::Failed(why));
        };
        let again = async {
            let project = self.saved_project(id, &j.to, &saved).await?;
            self.send(&j.to, &project, &saved, &mut None, &|_, _| {})
                .await?;
            there.saves.prepare_import(id).await?;
            there.saves.activate(r).await.map(drop)
        };
        self.answer(&j.to, again.await)
    }

    /// The workspace stays where it is. What the destination has of it goes when it can be
    /// reached.
    async fn undo(&self, j: &Journal, why: Option<Error>) {
        let id = j.workspace.as_str();
        if !j.recover
            && self.reachable(&j.from)
            && let Ok(s) = self.of(&j.from)
        {
            let _ = s.saves.unquiesce(id).await;
        }
        let import = Left {
            workspace: id.to_owned(),
            place: j.to.clone(),
            generation: None,
        };
        self.mover.leave(Some(import), |_| false).await;
        self.mover.tried.lock().remove(id);
        let kept = match why {
            None => None,
            Some(e) => {
                let written = self.mover.write(id, false, |j| {
                    j.step = Step::Failed;
                    j.error = e.message;
                    j.sending = None;
                });
                written.await.ok()
            }
        };
        match kept {
            Some(()) => self.publish_moves(),
            None => self.mover.drop_job(id).await,
        }
        let me = self.me.upgrade();
        if let Some(me) = me {
            self.handle.spawn(async move { me.sweep_left().await });
        }
    }

    /// Clears what moves left on machines that can be reached now.
    pub(super) async fn sweep_left(self: &Arc<Self>) {
        let mut tasks = Vec::new();
        let all = self.mover.left.lock().clone();
        for l in all {
            if !self.reachable(&l.place) {
                if self.remote(&l.place).is_none() {
                    // It was removed from this Recur: nothing can be cleared there.
                    self.mover.leave(None, |x| *x == l).await;
                }
                continue;
            }
            {
                let left = self.mover.left.lock();
                let mut clearing = self.mover.clearing.lock();
                let at = (l.workspace.clone(), l.place.clone());
                if clearing.contains(&at) || !left.contains(&l) {
                    continue;
                }
                clearing.push(at);
            }
            tasks.push(self.handle.spawn(Arc::clone(self).clear(l)));
        }
        for t in tasks {
            let _ = t.await;
        }
    }

    async fn clear(self: Arc<Self>, l: Left) {
        let done = match self.of(&l.place) {
            Err(e) => Err(e),
            Ok(s) => match l.generation {
                None => s.saves.drop_import(&l.workspace).await,
                Some(g) => {
                    let gone = s.saves.discard_copy(&l.workspace, g, false, false).await;
                    gone.map(drop)
                }
            },
        };
        let away = match &done {
            Err(e) => e.kind == ErrorKind::Unreached || !self.reachable(&l.place),
            Ok(()) => false,
        };
        if let Err(e) = &done {
            // A copy that is not what was released stays, and says so.
            tracing::info!("{} at {}: {}", l.workspace, l.place, e.message);
        }
        if !away {
            self.mover.leave(None, |x| *x == l).await;
        }
        self.mover
            .clearing
            .lock()
            .retain(|(w, p)| *w != l.workspace || *p != l.place);
        match self.remote(&l.place) {
            Some(r) => r.reload(Lists::WORKSPACES, None),
            None => drop(self.local_workspaces().await),
        }
    }
}

pub(super) fn title(w: &Workspace) -> String {
    let named = [&w.short, &w.goal, &w.branch];
    named
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or(&w.id)
        .clone()
}

/// In steps: each goes to every client.
fn percent(n: i64, of: i64) -> String {
    match of {
        of if of <= SMALL => String::new(),
        of => format!(", {}%", (n * 100 / of) / 5 * 5),
    }
}
