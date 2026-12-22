//! Keeping saves of what runs on the machines this process manages, and reading one while its
//! machine is out of reach (`docs/places.md`, Saves).
//!
//! A machine says that a save is due; this process takes it when it can. Nothing there waits for
//! it. One pull per machine and [`PULLS`] in all run at once, and a pull leaves the connection
//! idle at least as long as it used it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use parking_lot::Mutex;
use recur_domain::{Project, SAVE_PIECE, SaveMark, SavePart, Workspace, is_permanent};
use recur_engine::saves::store::{SaveStore, Saved};
use recur_services::api::{KeptSaves, ProjectInstall, SaveStatus, SavesOverview};
use recur_services::{AppEvent, AppServices, Error, Result, Services};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore};

use super::Router;
use super::remote::Remote;
use super::rows::{Lists, write_json};
use crate::client::Saved as SavedReads;
use crate::methods::dispatch;
use crate::protocol::{Args, CallError, ErrorCode};

const PULLS: usize = 2;
/// How long a burst of marks of one workspace is waited out.
const SETTLE: Duration = Duration::from_secs(2);
/// A workspace rests this many times as long as its last pull took: a large one, or one behind a
/// slow link, is saved less often.
const REST: u32 = 5;
const MIN_RETRY: Duration = Duration::from_secs(30);
const MAX_RETRY: Duration = Duration::from_secs(1800);
/// A piece that takes this long says that the link is busy or slow.
const SLOW: Duration = Duration::from_secs(2);
const MAX_PAUSE: Duration = Duration::from_secs(30);
/// Of one save, what is still to come.
const MAX_SAVE: i64 = 8 << 30;
/// Of a manifest, and of what sets a project up: both are kept as they are said.
const MAX_MANIFEST: usize = 16 << 20;
const MAX_PROJECT: usize = 1 << 20;
/// How long what a machine's saves take stands.
const HELD_AGE: Duration = Duration::from_secs(600);
/// As long as the store keeps parts that no save names.
const LOOSE_AGE: Duration = Duration::from_secs(86_400);
/// What stays free on the disk.
const KEEP_FREE: u64 = 2 << 30;
/// A pull that takes longer goes on beside the others': one from a machine that does not answer
/// would keep theirs from being taken. It ends when the workspace is somewhere else by then.
const PULL_LIMIT: Duration = Duration::from_secs(300);
const PRUNE: Duration = Duration::from_secs(3600);
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// A workspace its machine no longer lists, without having said that it was deleted.
const GONE: i64 = 7 * DAY;
/// Saves laid out to be read.
const VIEWS: usize = 3;

/// Pieces a move asks for at once.
pub(super) const AHEAD: i64 = 8;

pub(super) const TAKE_GONE: &str = "the machine no longer has the backup it took";

/// How many bytes of how many have come.
pub(super) type Told<'a> = &'a (dyn Fn(i64, i64) + Sync);

/// What a save can answer.
const READS: &[&str] = &[
    "agents.list_loop_agents",
    "artifacts.list_artifacts",
    "assets.fetch_asset",
    "code.commit_diff",
    "code.diff_stats",
    "code.diff_vs_base",
    "code.diff_working",
    "code.file_at_base",
    "code.file_at_head",
    "code.file_diff",
    "code.git_status",
    "code.list_changed_files",
    "code.list_commits",
    "code.list_files",
    "code.list_tree",
    "code.list_trees",
    "code.outline",
    "code.read_file",
    "code.staged_files",
    "code.unstaged_files",
    "code.working_status",
    "editor_session.get_editor_session",
    "observatory.list_findings",
    "workspaces.get_workspace",
    "workspaces.get_workspace_feed",
    "workspaces.last_assistant_text",
    "workspaces.list_closed_workspace_chats",
    "workspaces.list_workspace_chats",
    "workspaces.workspace_chat_items",
    "workspaces.workspace_chat_selection",
    "workspaces.workspace_chat_turn_diff",
    "workspaces.workspace_facts",
    "workspaces.workspace_sessions",
];

/// `saving.json`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Kept {
    /// The machines no saves are taken of.
    off: HashSet<String>,
    /// Saves of this machine are taken too.
    own: bool,
    workspaces: BTreeMap<String, Last>,
}

/// The newest save of a workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Last {
    mark: String,
    place: String,
    title: String,
    saved_at: i64,
    /// Since when its machine does not list it; 0 while it does.
    gone_since: i64,
    /// For how long it was seen to be gone, and when last. The clock may jump.
    gone_for: i64,
    looked_at: i64,
    /// What sets its project up where no machine has it any more.
    project: ProjectInstall,
}

impl Last {
    /// Some machine `has` the workspace, or none does. True when that says something new.
    fn looked(&mut self, has: bool, now: i64) -> bool {
        let before = (self.gone_since, self.looked_at);
        if has {
            (self.gone_since, self.gone_for, self.looked_at) = (0, 0, 0);
        } else if self.gone_since == 0 {
            (self.gone_since, self.looked_at) = (now, now);
        } else if !(0..HOUR).contains(&(now - self.looked_at)) {
            self.gone_for += (now - self.looked_at).clamp(0, DAY);
            self.looked_at = now;
        }
        before != (self.gone_since, self.looked_at)
    }

    fn over_due(&self) -> bool {
        self.gone_for >= GONE
    }
}

/// A save that is due.
struct Due {
    mark: String,
    at: Instant,
    failures: u32,
    why: String,
}

#[derive(Default)]
struct Queue {
    due: HashMap<String, Due>,
    /// When a workspace may be pulled again.
    rest: HashMap<String, Instant>,
    running: bool,
}

struct View {
    id: String,
    number: i64,
    services: Services,
    app: Arc<AppServices>,
    root: PathBuf,
    used: Instant,
}

pub(super) struct Saver {
    data_dir: PathBuf,
    store: OnceLock<Arc<SaveStore>>,
    kept: Mutex<Kept>,
    /// By machine; this one's key is its own.
    queues: Mutex<HashMap<String, Queue>>,
    wake: Notify,
    pulls: Semaphore,
    limit: Mutex<Duration>,
    rest: Mutex<u32>,
    /// What all saves take, and one machine's, as of when.
    held: Mutex<HashMap<String, (Instant, u64, u64)>>,
    /// What came of saves that are not whole, by machine and workspace.
    loose: Mutex<HashMap<(String, String), (Instant, u64)>>,
    /// Instead of the disk's, in tests.
    free: Mutex<Option<u64>>,
    /// By workspace.
    pulling: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    views: tokio::sync::Mutex<Vec<View>>,
    pruned: Mutex<Option<Instant>>,
    writing: tokio::sync::Mutex<()>,
    router: Weak<Router>,
}

fn now_ms() -> i64 {
    crate::devices::now_ms()
}

impl Saver {
    pub fn new(data_dir: &Path, router: Weak<Router>) -> Arc<Self> {
        let path = data_dir.join("saving.json");
        let kept = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::error!("{}: {e}", path.display());
                Kept::default()
            }),
            Err(_) => Kept::default(),
        };
        // What a process before this one laid out.
        let _ = std::fs::remove_dir_all(data_dir.join("saves/views"));
        Arc::new(Self {
            data_dir: data_dir.to_owned(),
            store: OnceLock::new(),
            kept: Mutex::new(kept),
            queues: Mutex::default(),
            wake: Notify::new(),
            pulls: Semaphore::new(PULLS),
            limit: Mutex::new(PULL_LIMIT),
            rest: Mutex::new(REST),
            held: Mutex::default(),
            loose: Mutex::default(),
            free: Mutex::default(),
            pulling: Mutex::default(),
            views: tokio::sync::Mutex::default(),
            pruned: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
            router,
        })
    }

    /// The saves, for a move or a restore.
    pub fn store(&self) -> Result<Arc<SaveStore>> {
        if let Some(s) = self.store.get() {
            return Ok(Arc::clone(s));
        }
        let opened = SaveStore::open(&self.data_dir).map_err(Error::from_display)?;
        Ok(Arc::clone(self.store.get_or_init(|| Arc::new(opened))))
    }

    async fn write(&self) {
        let _one = self.writing.lock().await;
        let path = self.data_dir.join("saving.json");
        let json = serde_json::to_value(&*self.kept.lock());
        let written = tokio::task::spawn_blocking(move || {
            json.map_err(std::io::Error::other)
                .and_then(|v| write_json(&path, &v))
        })
        .await;
        if let Ok(Err(e)) = written {
            tracing::error!("saving.json: {e}");
        }
    }

    fn on(&self, place: &str, own: Option<&str>) -> bool {
        let kept = self.kept.lock();
        match own == Some(place) {
            true => kept.own,
            false => !kept.off.contains(place),
        }
    }

    /// A machine says that a workspace came further.
    pub fn due(self: &Arc<Self>, place: &str, m: &SaveMark) {
        if !is_permanent(&m.workspace_id) {
            return;
        }
        {
            let kept = self.kept.lock();
            let saved = kept.workspaces.get(&m.workspace_id);
            if saved.is_some_and(|l| l.mark == m.mark && l.place == place) {
                return;
            }
        }
        let mut queues = self.queues.lock();
        let q = queues.entry(place.to_owned()).or_default();
        let at = Instant::now() + SETTLE;
        let due = q.due.entry(m.workspace_id.clone()).or_insert(Due {
            mark: String::new(),
            at,
            failures: 0,
            why: String::new(),
        });
        due.mark.clone_from(&m.mark);
        if due.failures == 0 {
            due.at = at.max(q.rest.get(&m.workspace_id).copied().unwrap_or(at));
        }
        let start = !std::mem::replace(&mut q.running, true);
        drop(queues);
        self.wake.notify_waiters();
        if start && let Some(router) = self.router.upgrade() {
            let (me, place) = (Arc::clone(self), place.to_owned());
            router.handle.spawn(me.run(place));
        }
    }

    /// Asks a machine for what was missed.
    pub async fn catch_up(self: &Arc<Self>, place: &str) {
        let Some(router) = self.router.upgrade() else {
            return;
        };
        if !self.on(place, router.own_key().as_deref()) {
            return;
        }
        let Ok(s) = router.of(place) else { return };
        let marks = match s.saves.list_save_marks().await {
            Ok(m) => m,
            Err(e) => return tracing::debug!("{place}: {e}"),
        };
        for m in &marks {
            self.due(place, m);
        }
    }

    /// Takes a machine's saves, one at a time, until none is due.
    async fn run(self: Arc<Self>, place: String) {
        loop {
            // Before it is looked at, so that what comes from then on is not slept through.
            let wake = self.wake.notified();
            let next = {
                let mut queues = self.queues.lock();
                let Some(q) = queues.get_mut(&place) else {
                    return;
                };
                let next = q.due.iter().min_by_key(|(_, d)| d.at);
                let Some((id, d)) = next.map(|(id, d)| (id.clone(), (d.mark.clone(), d.at))) else {
                    q.running = false;
                    return;
                };
                (id, d)
            };
            let (id, (mark, at)) = next;
            if at > Instant::now() {
                tokio::select! {
                    () = tokio::time::sleep_until(at.into()) => {}
                    () = wake => continue,
                }
            }
            let Some(router) = self.router.upgrade() else {
                return;
            };
            let place = place.as_str();
            let own = router.own_key();
            let key = (own.as_deref() != Some(place)).then_some(place);
            let connected = key.is_none_or(|k| router.remote(k).is_some_and(|r| r.connected()));
            if !self.on(place, own.as_deref()) || !connected || !router.seats.owns(key, &id) {
                // Asked for again when that changes.
                if let Some(q) = self.queues.lock().get_mut(place) {
                    q.due.remove(&id);
                }
                continue;
            }
            let began = Instant::now();
            let pulled = {
                let Ok(one) = self.pulls.acquire().await else {
                    return;
                };
                let mut one = Some(one);
                let limit = *self.limit.lock();
                let mut pull = std::pin::pin!(self.pull(&router, place, &id, None));
                loop {
                    tokio::select! {
                        r = &mut pull => break r,
                        () = tokio::time::sleep(limit) => drop(one.take()),
                    }
                    if !router.seats.owns(key, &id) {
                        break Err(Error::new("the workspace is on another machine"));
                    }
                }
            };
            drop(router);
            let took = began.elapsed();
            self.pulled(place, &id, &mark, took, pulled).await;
        }
    }

    async fn pulled(&self, place: &str, id: &str, mark: &str, took: Duration, r: Result<Saved>) {
        {
            let mut queues = self.queues.lock();
            let Some(q) = queues.get_mut(place) else {
                return;
            };
            let rest = Instant::now() + (took * *self.rest.lock()).min(MAX_RETRY);
            q.rest.insert(id.to_owned(), rest);
            let now = Instant::now();
            q.rest.retain(|_, at| *at > now);
            match (&r, q.due.get_mut(id)) {
                // More came meanwhile.
                (Ok(_), Some(d)) if d.mark != mark => {
                    d.at = rest;
                    d.failures = 0;
                    d.why.clear();
                }
                (Ok(_), _) => {
                    q.due.remove(id);
                }
                (Err(e), Some(d)) => {
                    let wait = MIN_RETRY * 2u32.saturating_pow(d.failures.min(8));
                    d.failures += 1;
                    d.at = now + wait.min(MAX_RETRY);
                    d.why.clone_from(&e.message);
                }
                (Err(_), None) => {}
            }
        }
        match r {
            Ok(s) => self.took(place, id, s).await,
            Err(e) => tracing::info!("save of {id}: {}", e.message),
        }
    }

    /// The newest save of a workspace is now `saved`, as it is at `place`.
    pub async fn took(&self, place: &str, id: &str, saved: Saved) {
        let known = self
            .kept
            .lock()
            .workspaces
            .get(id)
            .map(|l| l.project.clone());
        let project = match known.filter(|p| !p.name.is_empty()) {
            Some(p) => p,
            None => self.export(place, &saved.repo).await.unwrap_or_default(),
        };
        let m = saved.manifest;
        self.kept.lock().workspaces.insert(
            id.to_owned(),
            Last {
                mark: m.mark,
                place: place.to_owned(),
                title: m.title,
                saved_at: m.taken_at,
                project,
                ..Last::default()
            },
        );
        self.write().await;
        self.prune().await;
    }

    async fn export(&self, place: &str, repo: &str) -> Option<ProjectInstall> {
        let router = self.router.upgrade()?;
        if router.repo_project(repo).is_none()
            && let Some(r) = router.remote(place)
            && let Ok(services) = r.services()
        {
            // It may be newer than the list.
            r.fetch(&services, Lists::PROJECTS).await;
        }
        let shown = router.repo_project(repo)?;
        // Not a sandbox's word, which would have another project's code sent to it when it is made
        // again.
        let services = match router.is_box(place) {
            true => router.services_for(&shown).ok()?,
            false => router.of(place).ok()?,
        };
        let install = services.projects.export_project(&shown).await.ok()?;
        let mut install = Some(install).filter(|i| fits(i, MAX_PROJECT))?;
        if install.remote.is_empty() && install.link.is_empty() {
            // What it is recovered into is this project too, when its machine is back.
            install.link = format!("link:{}", crate::devices::random_hex(16));
            router.link(&services, &shown, &install.link).await.ok()?;
        }
        Some(install)
    }

    pub fn keeps(&self, id: &str) -> bool {
        self.kept.lock().workspaces.contains_key(id)
    }

    /// What sets up the project of a workspace that was saved.
    pub fn project(&self, id: &str) -> Option<ProjectInstall> {
        let kept = self.kept.lock();
        let project = &kept.workspaces.get(id)?.project;
        (!project.name.is_empty()).then(|| project.clone())
    }

    async fn prune(&self) {
        {
            let mut at = self.pruned.lock();
            if at.is_some_and(|t| t.elapsed() < PRUNE) {
                return;
            }
            *at = Some(Instant::now());
        }
        if let Ok(store) = self.store()
            && let Err(e) = store.prune(now_ms()).await
        {
            tracing::warn!("saves: {e}");
        }
    }

    /// Takes a save and keeps it. A move does not spare the connection, and is `told` how much of
    /// how much has come.
    pub async fn pull(
        &self,
        router: &Arc<Router>,
        place: &str,
        id: &str,
        told: Option<Told<'_>>,
    ) -> Result<Saved> {
        // A take is kept until the one after the next.
        let one = Arc::clone(self.pulling.lock().entry(id.to_owned()).or_default());
        let _one = one.lock().await;
        let store = self.store()?;
        let s = router.of(place)?;
        let repo = router.save_repo(place, id).await?;
        let have = store.have(id, &repo).await.map_err(Error::from_display)?;
        let m = s.saves.take_save(id, &have).await?;
        if m.workspace_id != id {
            return Err(Error::new("the machine answered with another workspace"));
        }
        if !fits(&m, MAX_MANIFEST) {
            return Err(Error::new("the backup is too large to keep"));
        }
        if !router.seats.may_say(id, m.generation) {
            return Err(Error::new("the machine answered with a bad generation"));
        }
        let parts: Vec<&SavePart> = m.parts.iter().chain(&m.code.bundle).collect();
        let left = |p: &SavePart| p.size - store.received(p);
        let mut want = HashSet::new();
        let coming = parts
            .iter()
            .filter(|p| want.insert(&p.sha256))
            .try_fold(0i64, |n, p| n.checked_add(left(p).max(0)))
            .filter(|n| *n <= MAX_SAVE)
            .ok_or_else(|| Error::new("the backup is too large to keep"))?;
        let free = self.free.lock().or_else(|| free_space(&self.data_dir));
        if free.is_some_and(|f| f < KEEP_FREE.saturating_add(coming as u64)) {
            return Err(Error::new("there is too little room on the disk for it"));
        }
        if let Some(free) = free {
            self.within_share(router, &store, place, coming as u64, free)
                .await?;
        }
        let counted = Loose {
            saver: self,
            store: &store,
            at: (place.to_owned(), id.to_owned()),
            parts: parts.iter().map(|p| (*p).clone()).collect(),
            coming,
        };
        let mut come = 0;
        for p in parts {
            self.part(&store, &s, id, p, told.map(|t| (t, come, coming)))
                .await?;
            come += left(p).max(0);
        }
        let number = store.commit(&repo, &m).await.map_err(Error::from_display)?;
        counted.whole();
        Ok(Saved {
            number,
            repo,
            manifest: m,
        })
    }

    /// One machine's saves are at most half of what all may be, so that it does not fill the disk
    /// that the others' are on. All sandboxes together are as one machine.
    async fn within_share(
        &self,
        router: &Router,
        store: &Arc<SaveStore>,
        place: &str,
        coming: u64,
        free: u64,
    ) -> Result<()> {
        let boxed = router.is_box(place);
        let places: Vec<String> = match boxed {
            true => router.boxes_of_all(),
            false => vec![place.to_owned()],
        };
        let (mut all, mut held) = (0u64, 0u64);
        for p in &places {
            let (a, h) = self.held_by(store, p).await?;
            (all, held) = (all.max(a), held.saturating_add(h));
        }
        let loose: u64 = {
            let mut loose = self.loose.lock();
            loose.retain(|_, (at, _)| at.elapsed() < LOOSE_AGE);
            let its = loose.iter().filter(|((p, _), _)| places.contains(p));
            its.map(|(_, (_, n))| n).sum()
        };
        let most = all.saturating_add(free).saturating_sub(KEEP_FREE) / 2;
        if held.saturating_add(loose).saturating_add(coming) <= most {
            return Ok(());
        }
        let whose = match boxed {
            true => "all sandboxes".to_owned(),
            false => router.name_of(place),
        };
        Err(Error::new(format!(
            "The backups of {whose} take half of the room for backups ({} GB). Delete some in Settings > Machines > Backups, or make room on the disk.",
            most >> 30
        )))
    }

    /// What all saves take, and those of one machine.
    async fn held_by(&self, store: &Arc<SaveStore>, place: &str) -> Result<(u64, u64)> {
        let known = self.held.lock().get(place).copied();
        if let Some((_, all, held)) = known.filter(|(at, ..)| at.elapsed() < HELD_AGE) {
            return Ok((all, held));
        }
        let (store, of) = (Arc::clone(store), place.to_owned());
        let looked = tokio::task::spawn_blocking(move || store.held(&of)).await;
        let looked = looked.map_err(Error::from_display)?;
        let (all, held) = looked.map_err(Error::from_display)?;
        let now = (Instant::now(), all, held);
        self.held.lock().insert(place.to_owned(), now);
        Ok((all, held))
    }

    async fn part(
        &self,
        store: &SaveStore,
        s: &Services,
        id: &str,
        p: &SavePart,
        told: Option<(Told<'_>, i64, i64)>,
    ) -> Result<()> {
        let mut here = store.received(p);
        let mut stuck = 0;
        while here < p.size {
            let began = Instant::now();
            let ahead = match told {
                Some(_) => AHEAD,
                None => 1,
            };
            let at = (0..ahead).map(|n| here + n * SAVE_PIECE as i64);
            let reads = at
                .filter(|at| *at < p.size)
                .map(|at| s.saves.read_save_part(id, &p.sha256, at));
            let pieces = futures::future::try_join_all(reads).await?;
            let took = began.elapsed();
            let before = here;
            for data in pieces {
                if data.is_empty() {
                    return Err(Error::new(TAKE_GONE));
                }
                let now = store.put_part(p, here, &data).await;
                here = now.map_err(Error::from_display)?;
            }
            stuck = if here > before { 0 } else { stuck + 1 };
            if stuck > 3 {
                return Err(Error::new("backup transfer stalled"));
            }
            if let Some((told, come, of)) = told {
                told(come + here, of);
                continue;
            }
            let pause = if took > SLOW { took * 3 } else { took };
            tokio::time::sleep(pause.min(MAX_PAUSE)).await;
        }
        Ok(())
    }

    /// The machine and mark of the newest save.
    pub fn mark(&self, id: &str) -> Option<(String, String)> {
        let kept = self.kept.lock();
        let last = kept.workspaces.get(id)?;
        Some((last.place.clone(), last.mark.clone()))
    }

    /// A person removed it: its saves stay a week.
    pub async fn gone(&self, id: &str) {
        self.deleted(id).await;
    }

    /// Its machine says that it was deleted there. What a machine says does not delete what is
    /// kept in case of that machine: the saves stay a week, as of one it no longer lists.
    async fn deleted(&self, id: &str) {
        for q in self.queues.lock().values_mut() {
            q.due.remove(id);
        }
        if let Some(l) = self.kept.lock().workspaces.get_mut(id) {
            l.looked(false, now_ms());
        }
        self.write().await;
    }

    /// A workspace is at another machine now; its newest save is as it was.
    pub async fn moved(self: &Arc<Self>, id: &str, place: &str) {
        if let Some(l) = self.kept.lock().workspaces.get_mut(id) {
            place.clone_into(&mut l.place);
            l.mark.clear();
            l.looked(true, 0);
        }
        self.write().await;
        self.catch_up(place).await;
    }

    /// A person deletes a workspace's saves.
    pub async fn delete(&self, id: &str) {
        self.held.lock().clear();
        for q in self.queues.lock().values_mut() {
            q.due.remove(id);
        }
        self.kept.lock().workspaces.remove(id);
        self.write().await;
        self.forget(id).await;
    }

    async fn forget(&self, id: &str) {
        self.close_views(id).await;
        if let Ok(store) = self.store()
            && let Err(e) = store.delete(id).await
        {
            tracing::warn!("saves of {id}: {e}");
        }
    }

    /// What a machine lists now. Saves of what it no longer lists stay a week: it may be a
    /// machine whose disk was lost.
    pub async fn listed(&self, router: &Router, place: &str, rows: &[Workspace]) {
        let there: HashSet<&str> = rows.iter().map(|w| w.id.as_str()).collect();
        let now = now_ms();
        let mut over = Vec::new();
        let changed = {
            let mut kept = self.kept.lock();
            let mut changed = false;
            for (id, last) in &mut kept.workspaces {
                if last.place != place {
                    continue;
                }
                // It may have moved to one that is not saved, or not yet.
                let has = there.contains(id.as_str()) || router.elsewhere(place, id);
                changed |= last.looked(has, now);
                if last.over_due() {
                    over.push(id.clone());
                }
            }
            for id in &over {
                kept.workspaces.remove(id);
            }
            changed
        };
        if changed || !over.is_empty() {
            self.write().await;
        }
        for id in over {
            self.forget(&id).await;
        }
    }

    pub async fn set(self: &Arc<Self>, place: &str, own: bool, on: bool) {
        {
            let mut kept = self.kept.lock();
            match (own, on) {
                (true, _) => kept.own = on,
                (false, true) => {
                    kept.off.remove(place);
                }
                (false, false) => {
                    kept.off.insert(place.to_owned());
                }
            }
        }
        self.write().await;
        if on {
            self.catch_up(place).await;
        }
    }

    pub fn status(&self, router: &Router, id: &str) -> SaveStatus {
        let place = router.seats.owner(id);
        let own = router.own_key();
        let key = place.clone().or(own.clone()).unwrap_or_default();
        let name = |k: &str| router.remote(k).map(|r| r.saved.lock().name.clone());
        let mut status = SaveStatus {
            keeper: router.opts.device_name.clone(),
            ..SaveStatus::default()
        };
        if let Some(l) = self.kept.lock().workspaces.get(id) {
            status.saved_at = l.saved_at;
        }
        let newest = self
            .store()
            .and_then(|s| s.newest(id).map_err(Error::from_display));
        if let Ok(Some(saved)) = newest {
            let skipped = saved.manifest.skipped.into_iter();
            status.left = skipped
                .map(|s| format!("{} ({})", s.path, s.reason))
                .collect();
        }
        let queues = self.queues.lock();
        let due = queues.get(&key).and_then(|q| q.due.get(id));
        status.behind = due.is_some();
        status.why = if !is_permanent(id) {
            "It was made by an older Recur, and is backed up once it has moved.".into()
        } else if !self.on(&key, own.as_deref()) {
            match name(&key) {
                Some(n) => format!("No backups are kept of {n}."),
                None => "No backups are kept of this machine.".into(),
            }
        } else {
            due.map(|d| d.why.clone()).unwrap_or_default()
        };
        status
    }

    pub async fn overview(&self) -> Result<SavesOverview> {
        let store = self.store()?;
        let (kept, off, own) = {
            let k = self.kept.lock();
            (
                k.workspaces.clone(),
                k.off.iter().cloned().collect::<Vec<_>>(),
                k.own,
            )
        };
        tokio::task::spawn_blocking(move || {
            let (bytes, each) = store.sizes().map_err(Error::from_display)?;
            let workspaces = store
                .workspaces()
                .into_iter()
                .map(|id| {
                    let last = kept.get(&id).cloned().unwrap_or_default();
                    let saves = store.list(&id).map_or(0, |l| l.len());
                    KeptSaves {
                        title: last.title,
                        machine: last.place,
                        saved_at: last.saved_at,
                        saves: saves as i64,
                        bytes: each.get(&id).copied().unwrap_or(0) as i64,
                        gone: last.gone_since != 0,
                        workspace_id: id,
                    }
                })
                .collect();
            Ok(SavesOverview {
                bytes: bytes as i64,
                off,
                own,
                workspaces,
            })
        })
        .await
        .map_err(Error::from_display)?
    }

    // ---- reading ----

    async fn close_views(&self, id: &str) {
        let closed: Vec<View> = {
            let mut views = self.views.lock().await;
            let (close, keep) = std::mem::take(&mut *views)
                .into_iter()
                .partition(|v| v.id == id);
            *views = keep;
            close
        };
        for v in closed {
            v.close().await;
        }
    }

    /// The services of a workspace's newest save.
    async fn view(&self, router: &Router, id: &str) -> Result<Services> {
        let store = self.store()?;
        let none = || Error::new("no backup of this workspace");
        let saved = store.newest(id).map_err(Error::from_display)?;
        let saved = saved.ok_or_else(none)?;
        let mut views = self.views.lock().await;
        if let Some(v) = views
            .iter_mut()
            .find(|v| v.id == id && v.number == saved.number)
        {
            v.used = Instant::now();
            return Ok(v.services.clone());
        }
        // The machine it was taken of, which it may have moved from since.
        let (kept_by, project) = saved.repo.split_once('/').unwrap_or_default();
        let project = Project {
            id: project.to_owned(),
            name: router.project_name(kept_by, project),
            ..Project::default()
        };
        let root = store.views().join(crate::devices::random_hex(8));
        let opened = store.lay_out(&saved, &project, &root).await;
        let db = match opened {
            Ok(db) => db,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&root);
                return Err(Error::from_display(e));
            }
        };
        let app = AppServices::over_save(db, &root).await;
        let view = View {
            id: id.to_owned(),
            number: saved.number,
            services: app.services(),
            app,
            root,
            used: Instant::now(),
        };
        let services = view.services.clone();
        views.push(view);
        let mut over: Vec<View> = views
            .extract_if(.., |v| v.id == id && v.number != saved.number)
            .collect();
        while views.len() > VIEWS
            && let Some(at) = (0..views.len()).min_by_key(|i| views[*i].used)
        {
            over.push(views.remove(at));
        }
        drop(views);
        for v in over {
            v.close().await;
        }
        Ok(services)
    }

    async fn read(
        &self,
        id: &str,
        method: &str,
        args: Args,
    ) -> std::result::Result<String, CallError> {
        let offline = |e: Error| CallError::new(ErrorCode::Offline, e.message);
        let router = self.router.upgrade();
        let router = router.ok_or_else(|| offline(Error::new("closing")))?;
        let services = self.view(&router, id).await.map_err(offline)?;
        match dispatch(&services, method, args) {
            Some(call) => call.await,
            None => Err(offline(Error::new("not in a backup"))),
        }
    }
}

/// A save on its way: what came of it counts as its machine's, also when it is never whole.
struct Loose<'a> {
    saver: &'a Saver,
    store: &'a SaveStore,
    at: (String, String),
    parts: Vec<SavePart>,
    coming: i64,
}

impl Loose<'_> {
    fn whole(mut self) {
        self.saver.loose.lock().remove(&self.at);
        let came = u64::try_from(self.coming).unwrap_or(0);
        for (place, (_, all, held)) in self.saver.held.lock().iter_mut() {
            *all += came;
            if *place == self.at.0 {
                *held += came;
            }
        }
        self.parts.clear();
    }
}

impl Drop for Loose<'_> {
    fn drop(&mut self) {
        if self.parts.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let mine = self.parts.iter().filter(|p| seen.insert(&p.sha256));
        let left: i64 = mine.map(|p| (p.size - self.store.received(p)).max(0)).sum();
        let came = u64::try_from(self.coming - left).unwrap_or(0);
        let mut loose = self.saver.loose.lock();
        let entry = loose.entry(self.at.clone());
        let kept = entry.or_insert_with(|| (Instant::now(), 0));
        *kept = (Instant::now(), kept.1 + came);
    }
}

impl View {
    async fn close(self) {
        self.app.shutdown().await;
        drop((self.services, self.app));
        let root = self.root;
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(root)).await;
    }
}

fn fits<T: Serialize>(v: &T, most: usize) -> bool {
    serde_json::to_vec(v).is_ok_and(|j| j.len() <= most)
}

fn free_space(dir: &Path) -> Option<u64> {
    let s = nix::sys::statvfs::statvfs(dir).ok()?;
    // 32 bits on macOS, 64 on Linux.
    #[allow(clippy::useless_conversion)]
    let blocks = u64::from(s.blocks_available());
    Some(blocks * s.fragment_size())
}

/// Reads of one machine's workspaces, answered from saves.
struct Reads {
    place: String,
    /// It can be woken.
    sandbox: bool,
    saver: Arc<Saver>,
    /// A view polls the answer on its own executor, and a save is read with git.
    handle: tokio::runtime::Handle,
}

impl SavedReads for Reads {
    fn read(
        &self,
        method: &str,
        args: &Args,
    ) -> Option<BoxFuture<'static, std::result::Result<String, CallError>>> {
        if !READS.contains(&method) {
            return None;
        }
        let id = match method {
            "workspaces.get_workspace" => args.str("id").to_owned(),
            "assets.fetch_asset" => crate::ids::url_workspace(args.str("url"))?,
            _ => args.str("workspace_id").to_owned(),
        };
        if !is_permanent(&id) {
            return None;
        }
        let known = self.saver.kept.lock().workspaces.get(&id).cloned()?;
        if known.place != self.place {
            return None;
        }
        let saver = Arc::clone(&self.saver);
        let wakes = self.sandbox && method == "code.read_file";
        let (method, args) = (method.to_owned(), args.clone());
        let handle = self.handle.clone();
        Some(Box::pin(async move {
            let read = handle.spawn(async move { saver.read(&id, &method, args).await });
            let read = match read.await {
                Ok(read) => read,
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => Err(CallError::new(ErrorCode::Internal, e.to_string())),
            };
            match read {
                Err(e) if wakes => Err(CallError {
                    message: "This file is not in the sandbox's backup. Wake it to open the file."
                        .into(),
                    ..e
                }),
                read => read,
            }
        }))
    }
}

impl Router {
    /// For tests.
    #[doc(hidden)]
    pub fn set_pull_limit(&self, limit: Duration) {
        *self.saver.limit.lock() = limit;
    }

    /// For tests, where a loaded machine rests longer than anyone waits.
    #[doc(hidden)]
    pub fn set_save_rest(&self, times: u32) {
        *self.saver.rest.lock() = times;
    }

    /// For tests.
    #[doc(hidden)]
    pub fn set_free_space(&self, bytes: u64) {
        *self.saver.free.lock() = Some(bytes);
    }

    /// The saves this process keeps.
    pub fn save_store(&self) -> Result<Arc<SaveStore>> {
        self.saver.store()
    }

    /// Whether a machine, by key, has a workspace and did not let it go.
    fn holds(&self, place: &str, id: &str) -> bool {
        let own = self.own_key();
        let place = (own.as_deref() != Some(place)).then_some(place);
        self.seats.holds(place, id)
    }

    /// Whether another machine than this one, by key, has a workspace.
    fn elsewhere(&self, place: &str, id: &str) -> bool {
        let own = self.own_key();
        let place = (own.as_deref() != Some(place)).then_some(place);
        self.seats.elsewhere(place, id)
    }

    pub(super) async fn catch_up(&self, place: &str) {
        self.saver.catch_up(place).await;
    }

    pub(super) async fn saves_listed(&self, place: &str, rows: &[Workspace]) {
        self.saver.listed(self, place, rows).await;
    }

    /// A machine this process manages, or itself.
    pub(super) fn of(&self, place: &str) -> Result<Services> {
        match self.own_key().as_deref() == Some(place) {
            true => Ok(self.local.clone()),
            false => self.on_machine(place),
        }
    }

    /// Where the code of a workspace's saves is. Machines share nothing there: one could name
    /// another's commits.
    pub async fn save_repo(&self, place: &str, id: &str) -> Result<String> {
        let gone = || Error::new("the machine does not list this workspace");
        let project = match self.remote(place) {
            Some(r) => {
                let shown = {
                    let rows = r.rows.lock();
                    let w = rows.workspaces.iter().find(|w| w.id == id);
                    w.map(|w| w.project_id.clone()).ok_or_else(gone)?
                };
                r.place.own_project(&shown).map_err(Error::from)?
            }
            None => self.local.workspaces.get_workspace(id).await?.project_id,
        };
        Ok(format!("{place}/{project}"))
    }

    /// The name of a project of a machine, by its id there.
    fn project_name(&self, place: &str, own: &str) -> String {
        let name = self.remote(place).and_then(|r| {
            let shown = r.place.project(own);
            let rows = r.rows.lock();
            let p = rows.projects.iter().find(|p| p.id == shown);
            p.map(|p| p.name.clone())
        });
        name.unwrap_or_else(|| own.to_owned())
    }

    pub(super) fn saved_reads(&self, r: &Remote) -> Option<Arc<dyn SavedReads>> {
        r.managed_here().then(|| {
            Arc::new(Reads {
                place: r.key.clone(),
                sandbox: r.is_sandbox(),
                saver: Arc::clone(&self.saver),
                handle: self.handle.clone(),
            }) as Arc<dyn SavedReads>
        })
    }

    /// An event of this machine or of one it manages.
    pub(super) fn save_event(&self, place: &str, ev: &AppEvent) {
        match ev {
            AppEvent::SaveDue(m) => {
                if self.saver.on(place, self.own_key().as_deref()) {
                    self.saver.due(place, m);
                }
            }
            AppEvent::WorkspaceDeleted(w) => {
                let (saver, id) = (Arc::clone(&self.saver), w.workspace_id.clone());
                let known = saver.kept.lock().workspaces.get(&id).cloned();
                // A copy that is discarded after a move is not the workspace.
                if known.is_some_and(|l| l.place == place) && self.holds(place, &id) {
                    self.handle.spawn(async move { saver.deleted(&id).await });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_gone_is_kept_a_week() {
        let mut l = Last::default();
        l.looked(false, 5 * DAY);
        assert_eq!(l.gone_since, 5 * DAY);
        for day in 6..=11 {
            l.looked(false, day * DAY);
            assert!(!l.over_due(), "{day}");
        }
        assert_eq!(l.gone_since, 5 * DAY, "from the first time");
        l.looked(false, 12 * DAY);
        assert!(l.over_due());
        l.looked(true, 13 * DAY);
        assert!(!l.over_due() && l.gone_since == 0, "it is back");
    }

    /// A clock that was wrong, or a Manager that was off, makes no week.
    #[test]
    fn a_clock_that_jumps_takes_no_saves() {
        let mut l = Last::default();
        l.looked(false, 1);
        l.looked(false, 20_000 * DAY);
        assert!(!l.over_due());
        l.looked(false, 3);
        l.looked(false, 20_000 * DAY);
        assert!(!l.over_due());
    }

    /// Every read is a method there is, and names its workspace.
    #[test]
    fn reads_are_methods() {
        for read in READS {
            let m = crate::METHODS.iter().find(|m| m.name == *read).unwrap();
            let names = ["workspace_id", "id", "url"];
            assert!(m.args.iter().any(|(a, _)| names.contains(a)), "{read}");
        }
        assert!(READS.is_sorted());
    }
}
