//! Sandboxes: boxes this process has a provider make, run, put to sleep and delete, each a machine
//! of one workspace (`docs/places.md`, Sandboxes).
//!
//! One task per box ([`life`]). Its record (`sandboxes/<workspace>.json`) is on disk before each
//! step, so whatever dies, this process goes on with it or undoes it when it is back. The provider
//! says what runs; a box says what it does, which decides nothing beyond its limits.

mod api;
mod firecrab;
mod github;
mod incus;
mod life;
mod prepare;
pub(in crate::router) mod start;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use recur_domain::{UserQuestion, Workspace, WorkspaceStart, is_permanent, machine_key};
use recur_runners::apple::Apple;
use recur_runners::docker::Docker;
use recur_runners::driver::{self, Driver};
use recur_runners::e2b::E2b;
use recur_runners::firecrab::Firecrab;
use recur_runners::incus::Incus;
use recur_runners::instabox::Instabox;
use recur_runners::sprites::Sprites;
use recur_runners::vercel::Vercel;
use recur_runners::{Artifact, Secret};
use recur_services::api::{
    Sandbox, SandboxAction, SandboxCheck, SandboxChoice, SandboxKind, SandboxLimits, SandboxLive,
    SandboxNetwork, SandboxOrphan, SandboxPrepared, SandboxProfile, SandboxProvider, SandboxState,
    Sandboxes,
};
use recur_services::events::MachinesChanged;
use recur_services::{AppEvent, Error, Result, Services};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::Router;
use super::moves::{movable_id, write_durable};
use super::remote::Remote;
use crate::client::{Target, Waker};
use crate::devices::{now_ms, random_hex};
use crate::github_login::{lends_github, proxy_logins};
use crate::model_proxy::ModelProxy;
use crate::protocol::{Args, CallError, ErrorCode, line};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
/// Sandboxes that are not deleted: each has a disk, which may cost.
const MOST: usize = 20;
/// Longest a person's action waits for its sandbox.
const WAKING: Duration = Duration::from_secs(600);

/// Calls that a sleeping sandbox wakes for: what a person does, and nothing a view asks by itself.
const WAKES: &[&str] = &[
    "briefing.message_workspace",
    "code.commit",
    "code.commit_staged",
    "code.copy",
    "code.create_file",
    "code.delete",
    "code.discard_all",
    "code.discard_file",
    "code.generate_commit_message",
    "code.mkdir",
    "code.rename",
    "code.replace_in_files",
    "code.stage",
    "code.unstage",
    "code.write_file",
    "escalation.answer_escalation",
    "maestro.send_maestro_message",
    "permissions.answer_permission",
    "questions.answer_question",
    "terminal.open_terminal",
    "workspaces.approve_plan",
    "workspaces.close_workspace_chat",
    "workspaces.create_workspace_chat",
    "workspaces.delete_workspace",
    "workspaces.engage_loop",
    "workspaces.engage_loop_with",
    "workspaces.fork_workspace_chat",
    "workspaces.fork_workspace_chat_to_workspace",
    "workspaces.mark_workspace_merged",
    "workspaces.merge_workspace",
    "workspaces.open_workspace_pr",
    "workspaces.pull_workspace_pr",
    "workspaces.remember_workspace_chat_selection",
    "workspaces.remember_workspace_chat_simplify",
    "workspaces.remove_workspace",
    "workspaces.reset_workspace_chat",
    "workspaces.restart_loop",
    "workspaces.resume_loop",
    "workspaces.retry_loop",
    "workspaces.retry_workspace_setup",
    "workspaces.send_workspace_message",
    "workspaces.set_workspace_base_branch",
    "workspaces.update_workspace_with_base",
];

pub(super) const ONLY_A_BOX: &str =
    "This project only exists in a sandbox. Add it on a machine first.";

/// Makes drivers, and says which host goes into a box.
pub trait Drivers: Send + Sync {
    /// `manager` tags everything made, so that only what is this Manager's is ever touched.
    fn driver(
        &self,
        provider: &SandboxProvider,
        key: &str,
        manager: &str,
    ) -> driver::Result<Arc<dyn Driver>>;

    fn artifact(&self, arch: &'static str) -> BoxFuture<'_, std::result::Result<Artifact, String>>;
}

/// The shipped drivers, and the host of this very version.
pub struct ShippedDrivers {
    pub cache: PathBuf,
}

impl Drivers for ShippedDrivers {
    fn driver(
        &self,
        p: &SandboxProvider,
        key: &str,
        manager: &str,
    ) -> driver::Result<Arc<dyn Driver>> {
        Ok(match p.kind {
            SandboxKind::Docker if !p.ssh.is_empty() => {
                Arc::new(Docker::over_ssh(&p.ssh, manager)?)
            }
            SandboxKind::Docker => {
                let context = Some(p.context.as_str()).filter(|c| !c.is_empty());
                Arc::new(Docker::new(context, manager)?)
            }
            SandboxKind::Vercel => {
                let key = Secret::new(key);
                Arc::new(Vercel::new(key, &p.team, &p.project, manager)?)
            }
            SandboxKind::Incus => Arc::new(Incus::new(&p.ssh, manager)?),
            SandboxKind::Sprites => Arc::new(Sprites::new(Secret::new(key), manager)?),
            SandboxKind::Apple => {
                let ssh = Some(p.ssh.as_str()).filter(|s| !s.is_empty());
                Arc::new(Apple::new(ssh, manager)?)
            }
            SandboxKind::Firecrab => {
                let ssh = Some(p.ssh.as_str()).filter(|s| !s.is_empty());
                Arc::new(Firecrab::new(ssh, manager)?)
            }
            SandboxKind::E2b => Arc::new(E2b::new(Secret::new(key), &p.server, manager)?),
            SandboxKind::Instabox => Arc::new(Instabox::new(Secret::new(key), manager)?),
        })
    }

    fn artifact(&self, arch: &'static str) -> BoxFuture<'_, std::result::Result<Artifact, String>> {
        Box::pin(async move {
            let found = super::hosts::host_artifact(&self.cache, "linux", arch).await;
            found.map_err(|e| format!("Can't find the Recur host binary for sandboxes. {e}"))
        })
    }
}

/// `sandboxes/config.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Config {
    providers: Vec<SandboxProvider>,
    profiles: Vec<SandboxProfile>,
    limits: SandboxLimits,
    checks: BTreeMap<String, SandboxCheck>,
    /// What ran, in ms, by month (`2026-11`).
    used: BTreeMap<String, i64>,
    /// By provider and project.
    prepared: Vec<Prepared>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Prepared {
    provider: String,
    project: String,
    /// The size of the box it was made in: an E2B or InstaBox snapshot keeps it.
    cpus: i64,
    memory_mb: i64,
    snapshot: String,
    /// The host in it, and the base it was made of.
    version: String,
    tip: String,
    at: i64,
    /// The box it is made in, while it is.
    making: String,
}

/// Where a box is in its life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    /// On its way to have the workspace ([`start`]).
    #[default]
    Starting,
    Up,
    Sleeping,
    Asleep,
    Waking,
    Deleting,
    Deleted,
    /// Its disk is gone.
    Lost,
    Failed,
    /// Its workspace is somewhere else, and nothing of it is left here.
    Gone,
}

/// `sandboxes/boxes/<workspace>.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Record {
    workspace: String,
    /// All it had when that was last known, its own first.
    workspaces: Vec<String>,
    title: String,
    /// Its permanent id, also after it was deleted and made again.
    machine: String,
    /// What the provider calls the box; another one each time it is made.
    name: String,
    provider: String,
    /// As it was when the box was made.
    profile: SandboxProfile,
    /// As this router shows it.
    project: String,
    join_key: String,
    phase: Phase,
    /// The box was asked for, so there may be one.
    asked: bool,
    /// The box, by name, whose host was reached: from then on what it says of itself is not what
    /// decides how it is made.
    reached: String,
    /// The workspace is in it.
    delivered: bool,
    /// What it starts with; not for one that moves in.
    start: Option<WorkspaceStart>,
    base_tip: String,
    /// The workspace moves in.
    moving_in: bool,
    stop: bool,
    row: Option<Workspace>,
    /// No save has everything on its disk.
    unsaved: bool,
    /// It was looked at once since it stopped by itself.
    collected: bool,
    /// Wake it only to take its save.
    collecting: bool,
    /// What it was for is done.
    finished: bool,
    needs_you: bool,
    next_due: i64,
    questions: Vec<UserQuestion>,
    since: i64,
    ends: i64,
    /// At the latest, whatever works.
    cap: i64,
    keep_until: i64,
    ran: i64,
    /// Until when that was counted.
    counted: i64,
    discard: bool,
    /// A person removed its workspace.
    removed: bool,
    /// Its workspace went on without it: its box stays, for a person to decide about.
    left: bool,
    /// What it starts with was on its way into the box.
    begun: bool,
    /// When a person last asked for it to run, in Unix ms; 0 when something else did.
    began: i64,
    /// How long it ran since a time without a person having asked, in ms.
    auto_from: i64,
    auto_ran: i64,
    /// It is being made again from its save.
    restoring: bool,
    /// A person moves it into a new box of another provider or profile, made from the save this
    /// one takes as it goes to sleep.
    move_to: Option<Moved>,
    /// The box it moves out of, asleep: it goes once the new one has the workspace, and is what
    /// it stays in when that fails.
    leaving: Option<Moved>,
    why: String,
    made: i64,
}

/// A box of a move between boxes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Moved {
    provider: String,
    profile: SandboxProfile,
    name: String,
    reached: String,
}

impl Record {
    fn key(&self) -> String {
        machine_key(&self.machine).unwrap_or_default()
    }

    fn runs(&self) -> bool {
        self.since != 0
    }

    /// Nobody asked for this run.
    fn by_itself(&self) -> bool {
        self.began == 0
    }

    /// Until when it ran, if it stopped by itself: its end at the latest.
    fn ran_until(&self, now: i64) -> i64 {
        if self.ends == 0 {
            now
        } else {
            now.min(self.ends)
        }
    }
}

struct Job {
    record: Record,
    now: String,
    /// What it waits for, and what it did when that came up.
    trouble: Option<(String, String)>,
    wake: Arc<Notify>,
    /// Ends what it does now, which is undone.
    cancel: CancellationToken,
    running: bool,
    /// Its host was found to be this Manager's, or couldn't be made so, since this process began.
    updated: bool,
}

/// See the module.
pub(super) struct Boxes {
    dir: PathBuf,
    config: Mutex<Config>,
    jobs: Mutex<BTreeMap<String, Job>>,
    /// The Manager's.
    told: Mutex<Sandboxes>,
    drivers: OnceLock<Arc<dyn Drivers>>,
    /// The host of this version for each provider's boxes, once found.
    hosts: Mutex<HashMap<String, Artifact>>,
    /// The engine that runs the boxes' agents' turns.
    pub(super) agents: OnceLock<Arc<recur_engine::Engine>>,
    /// What signs the model requests of the boxes' native CLIs.
    pub(super) model: OnceLock<Arc<ModelProxy>>,
    /// Read once: the OS's store may be slow.
    secrets: Mutex<BTreeMap<String, String>>,
    orphans: Mutex<Vec<SandboxOrphan>>,
    /// They are looked for by one at a time.
    sweeping: tokio::sync::Mutex<()>,
    live: Mutex<BTreeMap<String, SandboxLive>>,
    preparing: Mutex<HashMap<(String, String), SandboxPrepared>>,
    writing: Arc<tokio::sync::Mutex<()>>,
    /// One is started at a time, so that the limits hold.
    starting: tokio::sync::Mutex<()>,
    /// Since when nothing works in a box, and since when its host does not answer.
    idle: Mutex<HashMap<String, i64>>,
    silent: Mutex<HashMap<String, i64>>,
    /// When a person last looked at or acted on a box.
    person: Mutex<HashMap<String, i64>>,
    pace: Mutex<Pace>,
    router: Weak<Router>,
}

/// How often a running box is looked at; tests are in a hurry.
#[derive(Debug, Clone, Copy)]
struct Pace {
    look: Duration,
    retry: Duration,
    sweep: Duration,
    /// Of a profile's minutes.
    minute: i64,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            look: Duration::from_secs(15),
            retry: Duration::from_secs(5),
            sweep: Duration::from_secs(3600),
            minute: MINUTE,
        }
    }
}

fn month(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.format("%Y-%m").to_string())
        .unwrap_or_default()
}

/// What a provider's error means for a person, with what to do.
fn said(e: &driver::Error, provider: &str) -> String {
    use driver::Error as E;
    let said = match e {
        E::NotFound(m) => format!("{provider}: {m}. It may have been deleted at the provider."),
        E::Gone(m) => format!("{provider}: {m}."),
        E::Quota {
            message,
            retry_after: Some(_),
        } => format!("{provider} rate limit hit: {message}."),
        E::Quota { message, .. } => format!(
            "{provider} quota reached: {message}. Delete sandboxes, or raise the limit with {provider}."
        ),
        E::Auth(m) => {
            format!("{provider} rejected the key: {m}. Check it in Settings > Sandboxes.")
        }
        E::Transient { message, .. } => format!("Can't reach {provider}: {message}."),
        E::Rejected(m) => format!("{provider}: {m}."),
    };
    one_line(&said)
}

/// A driver's words and what to do, which it says after an empty line, in one line.
fn one_line(s: &str) -> String {
    let s = s
        .replace(".\n\n", ". ")
        .replace("?\n\n", "? ")
        .replace("\n\n", ". ");
    let s = s.replace('`', "");
    match s.strip_suffix("..") {
        Some(s) => format!("{s}."),
        None => s,
    }
}

/// Up, or straight back to sleep when a person asked for that while it woke.
fn up_or_back_to_sleep(r: &mut Record) {
    if r.stop {
        r.phase = Phase::Sleeping;
    } else {
        r.phase = Phase::Up;
        r.why.clear();
    }
}

/// What was asked for days ago, perhaps of a backup, runs nothing that nobody expects any more.
fn too_old(r: &mut Record, now: i64) {
    if r.began == 0 || now - r.began < 24 * HOUR {
        return;
    }
    match r.phase {
        Phase::Starting => {
            r.phase = Phase::Failed;
            r.why =
                "Requested over a day ago and never started. Retry to start it with its message."
                    .into();
        }
        // One that is made again is finished: it may have begun.
        Phase::Waking if !r.restoring && !r.collecting => r.phase = Phase::Asleep,
        _ => {}
    }
}

impl Boxes {
    pub fn new(data_dir: &Path, router: Weak<Router>) -> Self {
        let dir = data_dir.join("sandboxes");
        let mut config = match std::fs::read(dir.join("config.json")) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::error!("sandboxes/config.json: {e}");
                Config::default()
            }),
            Err(_) => Config::default(),
        };
        // What was being made is not any more, and its box goes.
        config.prepared.retain_mut(|p| {
            p.making.clear();
            !p.snapshot.is_empty()
        });
        Self {
            dir,
            config: Mutex::new(config),
            jobs: Mutex::default(),
            told: Mutex::default(),
            drivers: OnceLock::new(),
            hosts: Mutex::default(),
            agents: OnceLock::new(),
            model: OnceLock::new(),
            secrets: Mutex::default(),
            orphans: Mutex::default(),
            sweeping: tokio::sync::Mutex::default(),
            live: Mutex::default(),
            preparing: Mutex::default(),
            writing: Arc::default(),
            starting: tokio::sync::Mutex::default(),
            idle: Mutex::default(),
            silent: Mutex::default(),
            person: Mutex::default(),
            pace: Mutex::default(),
            router,
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join("boxes").join(format!("{id}.json"))
    }

    fn pace(&self) -> Pace {
        *self.pace.lock()
    }

    fn record(&self, id: &str) -> Option<Record> {
        self.jobs.lock().get(id).map(|j| j.record.clone())
    }

    /// The box that has a workspace of this id, its own or one made in it.
    fn of_workspace(&self, id: &str) -> Option<Record> {
        let jobs = self.jobs.lock();
        let has = |j: &&Job| j.record.workspaces.iter().any(|w| w == id);
        jobs.get(id)
            .or_else(|| jobs.values().find(has))
            .map(|j| j.record.clone())
    }

    /// Whether the box of machine `key` is lent this machine's GitHub login.
    pub(super) fn lends_github(&self, key: &str) -> bool {
        self.of_machine(key)
            .is_some_and(|r| lends_github(&r.profile))
    }

    fn of_machine(&self, key: &str) -> Option<Record> {
        let jobs = self.jobs.lock();
        let found = jobs.values().find(|j| j.record.key() == key);
        found.map(|j| j.record.clone())
    }

    /// Writes what is `to_write` once it is this one's turn.
    async fn durable(
        &self,
        path: PathBuf,
        to_write: impl FnOnce() -> serde_json::Result<Vec<u8>>,
    ) -> Result<()> {
        let one = Arc::clone(&self.writing).lock_owned().await;
        let json = to_write().map_err(Error::from_display)?;
        let written = tokio::task::spawn_blocking(move || {
            let _one = one;
            write_durable(&path, &json)
        });
        written
            .await
            .map_err(Error::from_display)?
            .map_err(Error::from_display)
    }

    async fn save_config(&self) -> Result<()> {
        let json = || serde_json::to_vec(&*self.config.lock());
        self.durable(self.dir.join("config.json"), json).await
    }

    /// Writes a record, then takes it over. An error leaves it as it was.
    async fn write(&self, id: &str, f: impl FnOnce(&mut Record)) -> Result<Record> {
        // Two writers of one record go one after the other, and neither's change is lost.
        let one = Arc::clone(&self.writing).lock_owned().await;
        let mut next = self
            .record(id)
            .ok_or_else(|| Error::new("sandbox not found"))?;
        f(&mut next);
        let (path, json) = (self.file(id), serde_json::to_vec(&next));
        let json = json.map_err(Error::from_display)?;
        // The turn ends once what was written is what the next writer reads.
        let written = tokio::task::spawn_blocking(move || (write_durable(&path, &json), one));
        let (written, _one) = written.await.map_err(Error::from_display)?;
        written.map_err(Error::from_display)?;
        let changed = {
            let mut jobs = self.jobs.lock();
            match jobs.get_mut(id) {
                Some(j) => {
                    j.record = next.clone();
                    true
                }
                None => false,
            }
        };
        if changed {
            self.changed();
        }
        Ok(next)
    }

    /// Writes what a step came to, unless a person asked for something else meanwhile.
    async fn advance(&self, rec: &Record, f: impl FnOnce(&mut Record)) -> Result<Record> {
        let from = rec.phase;
        self.write(&rec.workspace, |r| {
            if r.phase == from {
                f(r);
            }
        })
        .await
    }

    fn say(&self, id: &str, now: impl Into<String>) {
        let now = now.into();
        let changed = {
            let mut jobs = self.jobs.lock();
            let Some(j) = jobs.get_mut(id) else { return };
            let over = j.trouble.as_ref().is_some_and(|(_, at)| *at != now);
            let changed = j.now != now || over;
            if over {
                j.trouble = None;
            }
            j.now = now;
            changed
        };
        if changed {
            self.changed();
        }
    }

    /// Says what it waits for until it gets further than now.
    fn waits(&self, id: &str, why: &str) {
        if let Some(j) = self.jobs.lock().get_mut(id) {
            j.trouble = Some((why.to_owned(), j.now.clone()));
        }
        self.changed();
    }

    fn changed(&self) {
        if let Some(r) = self.router.upgrade() {
            r.publish_sandboxes();
        }
    }

    fn nudge(&self, id: &str) {
        if let Some(j) = self.jobs.lock().get(id) {
            j.wake.notify_one();
        }
    }

    async fn forget(&self, id: &str) {
        let path = self.file(id);
        let one = Arc::clone(&self.writing).lock_owned().await;
        let _ = tokio::task::spawn_blocking(move || {
            let _one = one;
            std::fs::remove_file(path)
        })
        .await;
        self.jobs.lock().remove(id);
        self.changed();
    }

    fn used(&self) -> i64 {
        let now = now_ms();
        let done = self.config.lock().used.get(&month(now)).copied();
        let jobs = self.jobs.lock();
        let running = jobs.values().filter(|j| j.record.runs());
        let more: i64 = running
            .map(|j| (j.record.ran_until(now) - j.record.counted).max(0))
            .sum();
        done.unwrap_or(0) + more
    }

    /// Why none may start or wake now.
    fn at_limit(&self, but: &str) -> Option<String> {
        let limits = self.config.lock().limits.clone();
        if limits.month_hours > 0 && self.used() >= limits.month_hours * HOUR {
            return Some(format!(
                "This month's {} sandbox hours are used up. Raise the limit in Settings > Sandboxes, or wait until next month.",
                limits.month_hours
            ));
        }
        let jobs = self.jobs.lock();
        let runs = |j: &&Job| {
            let r = &j.record;
            let coming = matches!(r.phase, Phase::Starting | Phase::Waking);
            (r.runs() || coming) && r.workspace != but
        };
        let making = self.preparing.lock();
        let making = making.values().filter(|p| !p.now.is_empty()).count();
        let running = (jobs.values().filter(runs).count() + making) as i64;
        (limits.at_once > 0 && running >= limits.at_once).then(|| {
            format!(
                "At the limit of {running} running sandboxes. Put one to sleep, or raise the limit in Settings > Sandboxes."
            )
        })
    }

    /// Why none may be made now: however few run, each has a disk.
    fn too_many(&self) -> Option<String> {
        let jobs = self.jobs.lock();
        let gone = |r: &Record| matches!(r.phase, Phase::Deleted | Phase::Lost | Phase::Gone);
        let there = jobs.values().filter(|j| !gone(&j.record)).count();
        (there >= MOST).then(|| {
            format!(
                "{there} sandboxes exist (running or asleep); the max is {MOST}. Delete some first."
            )
        })
    }

    /// Whether anything of this Manager's is at a provider, as far as it knows.
    fn in_use(&self, provider: &str) -> bool {
        let jobs = self.jobs.lock();
        let there = |r: &Record| r.provider == provider && (r.phase != Phase::Gone || r.asked);
        if jobs.values().any(|j| there(&j.record)) {
            return true;
        }
        drop(jobs);
        if self.orphans.lock().iter().any(|o| o.provider == provider) {
            return true;
        }
        let c = self.config.lock();
        c.prepared.iter().any(|p| p.provider == provider)
    }

    fn provider(&self, id: &str) -> Option<SandboxProvider> {
        let c = self.config.lock();
        c.providers.iter().find(|p| p.id == id).cloned()
    }

    /// At most, as the prices are documented: all of the CPU all of the time.
    fn estimate(&self, r: &Record, ran: i64) -> Option<f64> {
        let c = self.config.lock();
        let prices = &c.checks.get(&r.provider)?.prices;
        if prices.is_empty() {
            return None;
        }
        let of = |what: &str| {
            let p = prices.iter().find(|p| p.what.contains(what));
            p.map_or(0.0, |p| p.usd)
        };
        let hours = ran as f64 / HOUR as f64;
        let size = driver::Size {
            cpus: r.profile.cpus.clamp(1, 32) as u32,
            memory_mb: r.profile.memory_mb.clamp(512, 64 << 10) as u32,
        };
        let kind = c
            .providers
            .iter()
            .find(|p| p.id == r.provider)
            .map(|p| p.kind);
        let size = match kind {
            Some(SandboxKind::Vercel) => recur_runners::vercel::given(size),
            Some(SandboxKind::Sprites) => recur_runners::sprites::given(size),
            Some(SandboxKind::Instabox) => recur_runners::instabox::given(size),
            _ => size,
        };
        let (cpus, gb) = (f64::from(size.cpus), f64::from(size.memory_mb) / 1024.0);
        Some(hours * (cpus * of("CPU") + gb * of("Memory")))
    }

    fn shown(&self, j: &Job) -> Sandbox {
        let r = &j.record;
        let now = now_ms();
        let ran = r.ran;
        let provider = self.provider(&r.provider).unwrap_or_default();
        let state = match r.phase {
            Phase::Starting => SandboxState::Starting,
            Phase::Waking if r.collecting => SandboxState::Asleep,
            Phase::Waking => SandboxState::Starting,
            Phase::Up | Phase::Sleeping if r.needs_you => SandboxState::NeedsYou,
            Phase::Up | Phase::Sleeping => SandboxState::Running,
            Phase::Lost => SandboxState::Lost,
            Phase::Failed => SandboxState::Failed,
            _ if r.needs_you => SandboxState::NeedsYou,
            _ if r.finished => SandboxState::Finished,
            _ => SandboxState::Asleep,
        };
        let more = match r.runs() {
            true => (r.ran_until(now) - r.counted).max(0),
            false => 0,
        };
        Sandbox {
            workspace_id: r.workspace.clone(),
            machine: r.key(),
            title: r.title.clone(),
            profile: r.profile.id.clone(),
            profile_name: r.profile.name.clone(),
            provider: r.provider.clone(),
            provider_name: provider.name,
            kind: provider.kind,
            state,
            now: match &j.trouble {
                Some((why, _)) => line(why),
                None => line(&j.now),
            },
            why: line(&r.why),
            safe: r.delivered && !matches!(r.phase, Phase::Waking),
            deleted: r.phase == Phase::Deleted,
            unsaved: r.unsaved,
            saved: (self.router.upgrade()).is_some_and(|x| x.saver.keeps(&r.workspace)),
            since: r.since,
            ends: if r.runs() { r.ends } else { 0 },
            keep_until: if r.keep_until > now { r.keep_until } else { 0 },
            ran,
            as_of: r.counted,
            estimate: self.estimate(r, ran + more),
            network: network_words(&r.profile),
            moving_in: r.moving_in && !r.delivered,
            next_due: r.next_due,
            row: r.row.clone(),
            join_key: r.join_key.clone(),
            questions: match r.runs() && r.phase == Phase::Up {
                true => Vec::new(),
                false => r.questions.clone(),
            },
        }
    }

    /// What this process has, else its Manager's.
    pub fn view(&self) -> Sandboxes {
        let told = self.told.lock().clone();
        let own = self.own_view();
        if own.boxes.is_empty() && own.choices.is_empty() {
            return told;
        }
        let mut all = own;
        all.choices.extend(told.choices);
        all.boxes.extend(told.boxes);
        all
    }

    /// The sandboxes of this process, as its clients are told.
    pub fn own_view(&self) -> Sandboxes {
        let boxes: Vec<Sandbox> = {
            let jobs = self.jobs.lock();
            let shown = jobs.values().filter(|j| j.record.phase != Phase::Gone);
            shown.map(|j| self.shown(j)).collect()
        };
        let limit = self.at_limit("").or_else(|| self.too_many());
        let c = self.config.lock();
        let on = c.providers.iter().filter(|x| !x.off);
        let pairs = on.flat_map(|x| c.profiles.iter().map(move |p| (x, p)));
        let choices = pairs.map(|(provider, p)| {
            let check = c.checks.get(&provider.id).cloned().unwrap_or_default();
            SandboxChoice {
                provider: provider.id.clone(),
                profile: p.id.clone(),
                name: p.name.clone(),
                provider_name: provider.name.clone(),
                kind: provider.kind,
                cpus: p.cpus,
                memory_mb: p.memory_mb,
                run_min: p.run_min,
                asks: p.ask,
                why_not: match (self.drivers.get(), check.error.is_empty()) {
                    (None, _) => "Sandboxes aren't available in this Recur.".into(),
                    (_, false) => check.error,
                    _ => limit.clone().unwrap_or_default(),
                },
            }
        });
        let name = self.router.upgrade().map(|r| r.opts.device_name.clone());
        Sandboxes {
            choices: choices.collect(),
            boxes,
            manager: name.unwrap_or_default(),
        }
    }

    /// The Manager says what it has.
    pub fn told(&self, s: &Sandboxes) {
        let changed = {
            let mut told = self.told.lock();
            let changed = *told != *s;
            *told = s.clone();
            changed
        };
        if changed && let Some(r) = self.router.upgrade() {
            r.publish_sandboxes();
        }
    }
}

fn network_words(p: &SandboxProfile) -> String {
    let more = |n: usize| match n {
        0 => String::new(),
        1 => " and 1 more domain".to_owned(),
        n => format!(" and {n} more domains"),
    };
    match p.network {
        SandboxNetwork::Open => "Everything".into(),
        SandboxNetwork::Only => match p.domains.as_slice() {
            [] => "Nothing".into(),
            d => d.join(", "),
        },
        SandboxNetwork::Default => {
            format!("GitHub and package registries{}", more(p.domains.len()))
        }
    }
}

// ---- what the rest of the router asks ----

impl Router {
    /// Signs the sandboxes' model requests with the logins of `engine`'s providers
    /// (`docs/places.md`, Sandboxes).
    pub fn run_sandbox_agents(&self, engine: Arc<recur_engine::Engine>) {
        let e = Arc::clone(&engine);
        match ModelProxy::open(
            &self.opts.data_dir,
            Arc::new(move |lend| proxy_logins(&e, lend)),
        ) {
            Ok(p) => {
                let _ = self.boxes.model.set(p);
            }
            Err(e) => tracing::warn!("sandboxes: {e}"),
        }
        let _ = self.boxes.agents.set(engine);
    }

    /// Makes sandboxes from now on, with these drivers: goes on with those there are.
    pub fn serve_sandboxes(self: &Arc<Self>, drivers: Arc<dyn Drivers>) {
        if self.boxes.drivers.set(drivers).is_err() {
            return;
        }
        let me = Arc::downgrade(self);
        self.handle.spawn(async move {
            {
                let Some(r) = me.upgrade() else { return };
                let vault = Arc::clone(&r.opts.tokens);
                let load = move || {
                    let mut all = vault.load()?;
                    // Profiles once held model keys; nothing reads them now.
                    let old: Vec<String> = all
                        .keys()
                        .filter(|k| k.starts_with("sandbox-key:"))
                        .cloned()
                        .collect();
                    for k in old {
                        vault.set(&k, None)?;
                        all.remove(&k);
                    }
                    Ok::<_, std::io::Error>(all)
                };
                match tokio::task::spawn_blocking(load).await {
                    Ok(Ok(all)) => r.boxes.secrets.lock().extend(all),
                    Ok(Err(e)) => tracing::error!("sandboxes: {e}"),
                    Err(e) => tracing::error!("sandboxes: {e}"),
                }
                let ids: Vec<String> = r.boxes.jobs.lock().keys().cloned().collect();
                for id in ids {
                    r.run_box(id);
                }
            }
            loop {
                let Some(r) = me.upgrade() else { return };
                r.sweep_boxes().await;
                r.refresh_prepared().await;
                let wait = r.boxes.pace().sweep;
                drop(r);
                tokio::time::sleep(wait).await;
            }
        });
    }

    /// Tests: where the model proxy reaches every model host.
    #[doc(hidden)]
    pub fn set_model_upstream(&self, url: &str) {
        if let Some(p) = self.boxes.model.get() {
            p.set_upstream(url);
        }
    }

    /// Tests are in a hurry: how often a box is looked at, and what a profile's minute is, in ms.
    #[doc(hidden)]
    pub fn set_sandbox_pace(&self, look: u64, minute: i64) {
        *self.boxes.pace.lock() = Pace {
            look: Duration::from_millis(look),
            retry: Duration::from_millis(look),
            sweep: Duration::from_millis(look * 4),
            minute,
        };
    }

    /// The records of a process before this one. Their machines come after, with
    /// [`Router::load_machines`].
    pub(super) fn load_boxes(&self) {
        let dir = self.boxes.dir.join("boxes");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let read = std::fs::read(&path).map_err(Error::from_display);
            match read
                .and_then(|b| serde_json::from_slice::<Record>(&b).map_err(Error::from_display))
            {
                Ok(mut r) if movable_id(&r.workspace) => {
                    too_old(&mut r, now_ms());
                    let job = Job {
                        record: r,
                        now: String::new(),
                        trouble: None,
                        wake: Arc::default(),
                        cancel: CancellationToken::new(),
                        running: false,
                        updated: false,
                    };
                    let id = job.record.workspace.clone();
                    self.boxes.jobs.lock().insert(id, job);
                }
                Ok(_) => tracing::error!("{}: not a sandbox", path.display()),
                Err(e) => tracing::error!("{}: {e}", path.display()),
            }
        }
    }

    pub(super) fn publish_sandboxes(&self) {
        self.managed_changed();
        self.publish(AppEvent::MachinesChanged(MachinesChanged {
            sandboxes: true,
            ..Default::default()
        }));
    }

    /// Rows of workspaces whose sandbox does not list them, and the project each is in here.
    pub(super) fn sandbox_rows(&self) -> Vec<Workspace> {
        let boxes = self.boxes.view().boxes;
        let rows = boxes.into_iter().filter_map(|b| {
            let mut w = b.row?;
            w.project_id = self.project_joined(&b.join_key)?;
            Some(w)
        });
        rows.collect()
    }

    /// The shown project of a join key.
    fn project_joined(&self, key: &str) -> Option<String> {
        if key.is_empty() {
            return None;
        }
        let here = {
            let j = self.joined.lock();
            let found = j.projects.iter().flatten().find(|(_, k)| k == key);
            found.map(|(id, _)| id.clone())
        };
        here.or_else(|| {
            let all = self.remotes().into_iter();
            all.filter_map(|r| {
                let rows = r.rows.lock();
                let p = rows.projects.iter().find(|p| p.join_key == key);
                p.map(|p| p.id.clone())
            })
            .next()
        })
    }

    /// What sleeping sandboxes ask, in the ids of their rows here.
    pub(super) fn sandbox_questions(&self) -> Vec<UserQuestion> {
        let boxes = self.boxes.view().boxes;
        let mut out = Vec::new();
        for b in boxes {
            let Some(r) = self.remote(&b.machine) else {
                continue;
            };
            let own = |w: &str| w == b.workspace_id || self.seats.owns(Some(&b.machine), w);
            for mut q in b.questions {
                if own(&q.workspace_id) {
                    q.id = r.place.id(&q.id);
                    out.push(q);
                }
            }
        }
        out
    }

    /// Whether a machine is a sandbox that a person's action wakes.
    /// The keys of all sandboxes, as machines.
    pub(super) fn boxes_of_all(&self) -> Vec<String> {
        let all = self.remotes().into_iter().filter(|r| r.is_sandbox());
        all.map(|r| r.key.clone()).collect()
    }

    pub(super) fn sleeps(&self, key: &str) -> bool {
        let view = self.boxes.view();
        view.boxes.iter().any(|b| b.machine == key && b.wakes())
    }

    /// What wakes a sandbox of this process.
    pub(super) fn waker(&self, r: &Remote) -> Option<Arc<dyn Waker>> {
        let sandbox = r.saved.lock().sandbox.is_some();
        (sandbox && r.managed_here()).then(|| {
            Arc::new(WakeBox {
                key: r.key.clone(),
                router: self.me.clone(),
            }) as Arc<dyn Waker>
        })
    }

    /// Waits until the sandbox of a machine runs, waking it. For a person's action.
    async fn awake(self: &Arc<Self>, key: &str) -> Result<()> {
        let id = self
            .boxes
            .of_machine(key)
            .map(|r| r.workspace)
            .ok_or_else(|| Error::new("sandbox not found"))?;
        let until = tokio::time::Instant::now() + WAKING;
        let mut changed = self.managed_watch();
        let mut asked = 0;
        loop {
            let Some(r) = self.boxes.record(&id) else {
                return Err(Error::new("sandbox not found"));
            };
            let up = self.remote(key).is_some_and(|m| m.connected());
            match r.phase {
                Phase::Up if up => return Ok(()),
                Phase::Up | Phase::Waking | Phase::Starting => {}
                Phase::Sleeping | Phase::Deleting => {}
                // Found to be gone as it was to wake, it is made again from its save.
                Phase::Deleted if asked < 2 => {
                    asked += usize::from(self.wake_box(&id).await?);
                }
                Phase::Asleep if asked == 0 || r.why.is_empty() => {
                    asked += usize::from(self.wake_box(&id).await?);
                }
                // It was asked to wake, and said why not.
                Phase::Asleep | Phase::Deleted | Phase::Failed => return Err(Error::new(r.why)),
                Phase::Lost => {
                    return Err(Error::new(
                        "Sandbox lost. Continue from its latest backup somewhere else.",
                    ));
                }
                Phase::Gone => return Err(Error::new("This workspace has moved elsewhere.")),
            }
            let wait = tokio::time::timeout_at(until, changed.changed());
            if wait.await.is_err() {
                return Err(Error::new(
                    "The sandbox didn't wake within 10 minutes. Try again.",
                ));
            }
        }
    }
}

struct WakeBox {
    key: String,
    router: Weak<Router>,
}

impl Waker for WakeBox {
    fn wake(
        &self,
        method: &str,
        args: &Args,
    ) -> Option<BoxFuture<'static, std::result::Result<Option<String>, CallError>>> {
        let risk = method == "workspaces.workspace_discard_risk";
        if !risk && WAKES.binary_search(&method).is_err() {
            return None;
        }
        let (key, router) = (self.key.clone(), self.router.upgrade()?);
        let rec = router.boxes.of_machine(&key)?;
        if risk {
            if router.remote(&key).is_some_and(|r| r.connected()) {
                return None;
            }
            let risk = unseen_risk(&rec, args.str("id"), router.saver.keeps(&rec.workspace));
            let risk = serde_json::to_string(&risk).ok();
            return Some(Box::pin(async move { Ok(risk) }));
        }
        let removes = matches!(
            method,
            "workspaces.remove_workspace" | "workspaces.delete_workspace"
        );
        // A person's removal is trusted: a box that does not run ends from here, unwoken.
        let id = args.str("id").to_owned();
        if removes
            && id == rec.workspace
            && matches!(rec.phase, Phase::Asleep | Phase::Deleted | Phase::Lost)
        {
            let row = (method == "workspaces.remove_workspace").then(|| Workspace {
                id: id.clone(),
                archived: true,
                ..Workspace::default()
            });
            return Some(Box::pin(async move {
                router
                    .manager_sandbox_action(&id, SandboxAction::Remove)
                    .await?;
                Ok(Some(
                    serde_json::to_string(&row).map_err(Error::from_display)?,
                ))
            }));
        }
        // A box is not made again to be removed.
        if removes && rec.phase == Phase::Deleted {
            return None;
        }
        let removes = removes && args.str("id") == rec.workspace;
        // The call may be awaited off the runtime (the app's UI thread), and waking needs it.
        let handle = router.handle.clone();
        let waking = handle.spawn(async move {
            if removes {
                let write = router.boxes.write(&rec.workspace, |r| r.removed = true);
                write
                    .await
                    .map_err(|e| CallError::new(ErrorCode::Internal, e.message))?;
            }
            let woken = router.awake(&key).await;
            woken.map_err(|e| CallError::new(ErrorCode::Offline, e.message))?;
            Ok(None)
        });
        Some(Box::pin(async move {
            waking
                .await
                .map_err(|e| CallError::new(ErrorCode::Internal, e.to_string()))?
        }))
    }
}

/// What removing a workspace of a box that does not answer would throw away, as far as the
/// Manager knows: the box's last row, and whether a save has everything it last saw.
fn unseen_risk(rec: &Record, id: &str, saved: bool) -> String {
    let mut parts = Vec::new();
    let row = rec.row.as_ref().filter(|_| id == rec.workspace);
    if row.is_some_and(|w| w.diff.add + w.diff.del > 0) {
        parts.push("unmerged changes");
    }
    if !matches!(rec.phase, Phase::Deleted | Phase::Lost | Phase::Gone) {
        if !saved {
            parts.push("no backup");
        } else if rec.unsaved {
            parts.push("may have changes newer than its latest backup");
        }
    }
    parts.join("; ")
}

/// Where a box's host is, as a connection takes it.
fn target(address: &str) -> Result<Target> {
    Target::parse(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every call that wakes is a method, and in order.
    #[test]
    fn what_wakes_is_a_method_a_person_calls() {
        assert!(WAKES.is_sorted());
        for m in WAKES {
            assert!(crate::METHODS.iter().any(|x| x.name == *m), "{m}");
        }
        for quiet in [
            "workspaces.get_workspace",
            "workspaces.set_workspace_chat_focus",
        ] {
            assert!(WAKES.binary_search(&quiet).is_err());
        }
    }

    #[test]
    fn what_a_box_that_does_not_answer_risks_is_what_its_record_says() {
        let mut rec = Record {
            workspace: "w".into(),
            phase: Phase::Asleep,
            ..Record::default()
        };
        assert_eq!(unseen_risk(&rec, "w", true), "");
        assert_eq!(unseen_risk(&rec, "w", false), "no backup");
        rec.unsaved = true;
        let stopped = unseen_risk(&rec, "w", true);
        assert_eq!(stopped, "may have changes newer than its latest backup");
        let mut row = Workspace::default();
        row.diff.add = 3;
        rec.row = Some(row);
        assert!(unseen_risk(&rec, "w", true).starts_with("unmerged changes; "));
        assert_eq!(unseen_risk(&rec, "child", true), stopped);
        rec.phase = Phase::Deleted;
        assert_eq!(unseen_risk(&rec, "w", false), "unmerged changes");
    }

    #[test]
    fn a_month_is_the_calendars() {
        assert_eq!(month(1_795_500_000_000), "2026-11");
    }
}
