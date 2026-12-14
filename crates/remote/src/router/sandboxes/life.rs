//! What a box does, step by step: one task each.

use super::*;

use recur_domain::{Activity, SaveMark};
use recur_runners::driver::{State, retrying};
use recur_runners::provision;

use crate::protocol::line;

/// One look at a box's host.
const ASK: Duration = Duration::from_secs(15);
/// How long before its end a box is put to sleep, so that its last save is taken.
const BEFORE: i64 = 90_000;
/// A host that does not answer this long is started again.
const SILENT: i64 = 120_000;
/// Minutes after a person last looked or acted that bytes to a port keep a box awake.
const PORTS: i64 = 60;
/// What a hold of a deletion is renewed within.
const HOLD: i64 = 120_000;
/// The last save before sleep, and one that a box was only woken for.
const SAVING: Duration = Duration::from_secs(120);
const COLLECTING: Duration = Duration::from_secs(3600);
/// When a box is looked at again that does not do what it should.
const LATER: Duration = Duration::from_secs(60);
/// Of what a box says of itself, in bytes: it goes to every client with each change.
const MAX_SAID: usize = 32 << 10;

/// How a step ended.
pub(super) enum Stop {
    /// It is tried again in a while.
    Again(String),
    /// It is no use, and why.
    Off(String),
}

pub(super) type Stepped<T> = std::result::Result<T, Stop>;

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        match e.kind {
            recur_services::ErrorKind::Unreached => Self::Again(e.message),
            // This process is ending.
            _ if e.message.ends_with("was cancelled") => Self::Again(e.message),
            _ => Self::Off(e.message),
        }
    }
}

impl Router {
    pub(super) fn run_box(self: &Arc<Self>, id: String) {
        {
            let mut jobs = self.boxes.jobs.lock();
            let Some(job) = jobs.get_mut(&id) else { return };
            if self.boxes.drivers.get().is_none() || std::mem::replace(&mut job.running, true) {
                job.wake.notify_one();
                return;
            }
        }
        let me = Arc::downgrade(self);
        self.handle.spawn(async move {
            let mut tries = 0;
            loop {
                let Some(r) = me.upgrade() else { return };
                let Some(rec) = r.boxes.record(&id) else {
                    return;
                };
                let wake = match r.boxes.jobs.lock().get(&id) {
                    Some(j) => Arc::clone(&j.wake),
                    None => return,
                };
                let wait = match r.step_box(&rec).await {
                    Ok(wait) => {
                        tries = 0;
                        wait
                    }
                    Err(Stop::Again(why)) => {
                        tries += 1;
                        tracing::debug!("sandbox {id}: {:?}: {why}", rec.phase);
                        r.boxes.waits(&id, &why);
                        Some((r.boxes.pace().retry * tries).min(Duration::from_secs(120)))
                    }
                    Err(Stop::Off(why)) => {
                        tracing::info!("sandbox {id}: {:?}: {why}", rec.phase);
                        tries += 1;
                        r.box_failed(&rec, why).await;
                        Some(r.boxes.pace().retry)
                    }
                };
                drop(r);
                match wait {
                    Some(wait) => {
                        tokio::select! {
                            () = tokio::time::sleep(wait) => {}
                            () = wake.notified() => {}
                        }
                    }
                    None => wake.notified().await,
                }
            }
        });
    }

    /// What a step that is no use leaves behind.
    async fn box_failed(self: &Arc<Self>, rec: &Record, why: String) {
        let id = rec.workspace.as_str();
        let to = match rec.phase {
            Phase::Starting => Phase::Failed,
            // What was running or asleep still is, and can be tried again.
            Phase::Waking if rec.restoring => Phase::Deleted,
            Phase::Waking => Phase::Asleep,
            Phase::Deleting if rec.runs() => Phase::Up,
            Phase::Deleting => Phase::Asleep,
            Phase::Sleeping => Phase::Up,
            other => other,
        };
        self.boxes.say(id, "");
        let empty = to == Phase::Failed && !self.committed(rec) && !self.is_moving(id);
        if empty || rec.phase == Phase::Waking && rec.restoring {
            // Nothing of a person's is only in it.
            self.drop_started(rec).await;
        }
        if to == Phase::Asleep || to == Phase::Deleted {
            let _ = self.count_run(rec).await;
        }
        if rec.phase == Phase::Waking && rec.leaving.is_some() {
            if let Err(e) = self.stay_in_old_box(rec, &why).await {
                tracing::error!("sandbox {id}: {e}");
            }
            return;
        }
        let written = self.boxes.advance(rec, |r| {
            r.phase = to;
            r.why = why;
            (r.collecting, r.discard, r.stop) = (false, false, false);
            if to == Phase::Asleep || to == Phase::Deleted {
                (r.since, r.ends) = (0, 0);
            }
        });
        if let Err(e) = written.await {
            tracing::error!("sandbox {id}: {e}");
        }
    }

    pub(super) fn driver_of(&self, provider: &str) -> Stepped<(Arc<dyn Driver>, String)> {
        let p = self.boxes.provider(provider);
        let p = p.ok_or_else(|| {
            Stop::Off("This sandbox's provider was removed in Settings > Sandboxes.".to_owned())
        })?;
        Ok((self.driver_for(&p)?, p.name))
    }

    pub(super) fn driver_for(&self, p: &SandboxProvider) -> Stepped<Arc<dyn Driver>> {
        let off = |m: &str| Stop::Off(m.to_owned());
        let drivers = self.boxes.drivers.get();
        let drivers = drivers.ok_or_else(|| off("Sandboxes aren't available in this Recur."))?;
        let key = self.vault(&provider_item(&p.id)).unwrap_or_default();
        let manager = self.opts.machine_id.clone();
        let manager = manager.ok_or_else(|| off("this machine has no ID yet"))?;
        let made = drivers.driver(p, &key, &manager);
        made.map_err(|e| Stop::Off(said(&e, &p.name)))
    }

    /// A provider's answer as what it means for a step.
    pub(super) fn sorted<T>(r: driver::Result<T>, provider: &str) -> Stepped<T> {
        r.map_err(|e| match e {
            e if e.retry(0).is_some() => Stop::Again(said(&e, provider)),
            e => Stop::Off(said(&e, provider)),
        })
    }

    fn vault(&self, item: &str) -> Option<String> {
        self.boxes.secrets.lock().get(item).cloned()
    }

    pub(super) fn secret(&self, item: &str) -> Option<String> {
        self.vault(item)
    }

    /// Does what is next, and says when to look again.
    async fn step_box(self: &Arc<Self>, rec: &Record) -> Stepped<Option<Duration>> {
        let collected = !(rec.unsaved && !rec.collected);
        match rec.phase {
            Phase::Asleep | Phase::Deleted if rec.move_to.is_some() && collected => {
                self.into_new_box(rec).await.map(|()| Some(Duration::ZERO))
            }
            Phase::Up if rec.leaving.is_some() => {
                self.end_old_box(rec).await.map(|()| Some(Duration::ZERO))
            }
            // An agent worked when it was to go: it goes once that is over.
            Phase::Up if rec.move_to.is_some() => {
                self.boxes
                    .advance(rec, |r| r.phase = Phase::Sleeping)
                    .await?;
                Ok(Some(self.boxes.pace().retry))
            }
            Phase::Starting => self.start_box(rec).await.map(|()| Some(Duration::ZERO)),
            Phase::Waking => self.raise_box(rec).await.map(|()| Some(Duration::ZERO)),
            Phase::Up => self.look_at_box(rec).await,
            Phase::Sleeping => self
                .put_box_to_sleep(rec)
                .await
                .map(|()| Some(Duration::ZERO)),
            Phase::Deleting => self.delete_box(rec).await.map(|()| Some(Duration::ZERO)),
            Phase::Asleep => self.look_at_sleeper(rec).await,
            Phase::Gone => self.clear_box(rec).await.map(|()| None),
            Phase::Deleted | Phase::Lost if self.gone_on_elsewhere(rec) => {
                self.boxes.advance(rec, |r| r.phase = Phase::Gone).await?;
                Ok(Some(Duration::ZERO))
            }
            Phase::Failed if rec.runs() || rec.asked => self.look_at_failed(rec).await,
            Phase::Deleted | Phase::Lost | Phase::Failed => Ok(None),
        }
    }

    /// Its workspace was put somewhere else, so its record is of no use.
    fn gone_on_elsewhere(&self, rec: &Record) -> bool {
        let id = rec.workspace.as_str();
        self.seats.claimed(id) && !self.seats.owns(Some(&rec.key()), id) && !self.is_moving(id)
    }

    /// A workspace is somewhere else now, perhaps from a sandbox.
    pub(in crate::router) fn nudge_boxes(&self) {
        for j in self.boxes.jobs.lock().values() {
            j.wake.notify_one();
        }
    }

    // ---- awake ----

    async fn look_at_box(self: &Arc<Self>, rec: &Record) -> Stepped<Option<Duration>> {
        let id = rec.workspace.as_str();
        let pace = self.boxes.pace();
        let (d, provider) = self.driver_of(&rec.provider)?;
        let found = match d.describe(&rec.name).await {
            Ok(s) => s,
            Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                self.box_lost(rec, &provider).await?;
                return Ok(Some(Duration::ZERO));
            }
            Err(e) => {
                // It may well run on: only what the provider is needed for waits.
                self.boxes.say(id, said(&e, &provider));
                return Ok(Some(pace.look));
            }
        };
        match found.state {
            State::Running => {}
            State::Starting => return Ok(Some(pace.retry)),
            State::Stopping => {
                self.boxes.say(id, "Stopping");
                return Ok(Some(pace.retry));
            }
            State::Lost => {
                self.box_lost(rec, &provider).await?;
                return Ok(Some(Duration::ZERO));
            }
            State::Asleep => {
                self.box_stopped(rec).await?;
                return Ok(Some(Duration::ZERO));
            }
        }
        let now = now_ms();
        if let Some(ends) = found.expires.map(ms_of)
            && (ends - rec.ends).abs() > 2000
        {
            self.boxes.write(id, |r| r.ends = ends).await?;
        }
        self.count_run(rec).await?;
        let key = rec.key();
        let up = self.remote(&key).is_some_and(|r| r.connected());
        if !up {
            return self.box_silent(rec, &*d, now).await;
        }
        let s = self.of(&key)?;
        let asked = tokio::time::timeout(ASK, s.saves.activity()).await;
        let Ok(Ok(a)) = asked else {
            return self.box_silent(rec, &*d, now).await;
        };
        self.boxes.say(id, "");
        self.refresh_box(rec, &s).await?;
        if self.box_moved_on(rec).await? {
            return Ok(Some(Duration::ZERO));
        }
        let Some(rec) = self.boxes.record(id) else {
            return Ok(None);
        };
        // A person asked for something else meanwhile, such as its deletion: that comes next.
        if rec.phase != Phase::Up {
            return Ok(Some(Duration::ZERO));
        }
        if !(a.working || a.holding) && self.update_box(&rec, &*d).await? {
            return Ok(Some(Duration::ZERO));
        }
        self.judge(&rec, &*d, &a, now).await?;
        Ok(Some(pace.look))
    }

    /// Has a box whose agents are idle run this Manager's host, once a process: a Manager that
    /// was updated finds it so. Says whether its host started again.
    async fn update_box(&self, rec: &Record, d: &dyn Driver) -> Stepped<bool> {
        let id = rec.workspace.as_str();
        if self.boxes.jobs.lock().get(id).is_none_or(|j| j.updated) {
            return Ok(false);
        }
        let done = || {
            if let Some(j) = self.boxes.jobs.lock().get_mut(id) {
                j.updated = true;
            }
        };
        let Some(artifact) = self.box_artifact(rec, d).await else {
            return Ok(false);
        };
        let say = |s: &str| self.boxes.say(id, s);
        let updated = provision::update(d, &rec.name, &artifact, &say).await;
        self.boxes.say(id, "");
        match updated {
            Ok(false) => done(),
            Ok(true) => {
                done();
                self.boxes.say(id, "Connecting");
                // One that doesn't start is woken again once it is silent.
                let started = provision::restart(d, &rec.name).await;
                self.boxes.say(id, "");
                match started {
                    Ok(dial) => {
                        self.open_box(rec, &dial.address)?;
                        self.box_connects(rec, 60).await?;
                        return Ok(true);
                    }
                    Err(e) => tracing::info!("sandbox {id}: its new host didn't start: {e}"),
                }
            }
            // Its old host runs on: refused, or because a package it needs is kept out.
            Err(e @ driver::Error::Rejected(_)) => {
                tracing::info!("sandbox {id}: not updated: {e}");
                done();
                let why = format!(
                    "Recur couldn't update this sandbox: {}. Move it to a new sandbox to update it.",
                    line(&e.to_string())
                );
                self.boxes.waits(id, &why);
            }
            // An agent that began meanwhile, or what may work later: tried again at a later look.
            Err(e) => tracing::info!("sandbox {id}: not updated yet: {e}"),
        }
        Ok(false)
    }

    /// The host that boxes of this record's provider are to run, when this Recur has one. Found
    /// once a process; what fails is asked again the next time.
    pub(super) async fn box_artifact(&self, rec: &Record, d: &dyn Driver) -> Option<Artifact> {
        if let Some(a) = self.boxes.hosts.lock().get(&rec.provider) {
            return Some(a.clone());
        }
        let found = match d.check().await {
            Ok(account) => self.boxes.drivers.get()?.artifact(account.arch).await,
            Err(e) => Err(e.to_string()),
        };
        match found {
            Ok(a) => {
                let mut hosts = self.boxes.hosts.lock();
                hosts.insert(rec.provider.clone(), a.clone());
                Some(a)
            }
            Err(e) => {
                tracing::info!("sandboxes: no host to update boxes to: {e}");
                None
            }
        }
    }

    /// Decides what comes next for a box that answers. What it says about itself keeps it awake
    /// until its cap and no longer.
    async fn judge(
        self: &Arc<Self>,
        rec: &Record,
        d: &dyn Driver,
        a: &Activity,
        now: i64,
    ) -> Stepped<()> {
        let id = rec.workspace.as_str();
        let minute = self.boxes.pace().minute;
        let busy = a.working || a.holding;
        let looked = self.looked_at(rec) || rec.keep_until > now;
        if looked {
            self.boxes.person(id, now);
        }
        // A page that stays open asks by itself, so this holds only for a while.
        let client = self.remote(&rec.key()).and_then(|r| r.client().ok());
        let bytes = client.map_or(0, |c| c.port_bytes_at());
        let recent = self.boxes.pace().look.as_millis() as i64 * 2;
        let looked =
            looked || now - bytes < recent && now - self.boxes.person_at(id) < PORTS * minute;
        // An error is no "all is saved".
        let marks = tokio::time::timeout(ASK, self.marks(rec)).await;
        let kept = marks.map(|m| m.map(|m| self.all_kept(rec, &m)));
        let unsaved = busy || kept.map_or(rec.unsaved, |k| k.map_or(rec.unsaved, |k| !k));
        let idle = match busy || looked {
            true => 0,
            false => self.boxes.idle_for(id, now),
        };
        if busy || looked {
            self.boxes.not_idle(id);
        }
        let due = a.next_due.max(0);
        if (rec.needs_you, rec.next_due, rec.unsaved) != (a.needs_you, due, unsaved)
            || rec.finished == busy
        {
            let write = self.boxes.write(id, |r| {
                (r.needs_you, r.next_due, r.unsaved) = (a.needs_you, due, unsaved);
                r.finished = !busy && !a.needs_you;
            });
            write.await?;
        }
        // On its way, or gone with a copy left that is still to be cleared.
        if self.is_moving(id) || self.owned(rec).is_empty() && now < rec.cap {
            return Ok(());
        }
        let ends = if rec.ends == 0 {
            rec.cap
        } else {
            rec.ends.min(rec.cap)
        };
        let limits = self.boxes.config.lock().limits.clone();
        let over = limits.month_hours > 0 && self.boxes.used() >= limits.month_hours * HOUR;
        let before = BEFORE.min(minute);
        let time_over = now >= ends - before;
        if over && !busy || time_over && (now >= rec.cap - before || over || !busy) {
            let why = match (over, busy) {
                (true, _) => "This month's sandbox hours are used up.",
                (_, true) => {
                    "Reached max run time while an agent was working. Send a message to continue."
                }
                (_, false) => "Reached max run time.",
            };
            return self.to_sleep(rec, why, true).await;
        }
        if idle >= rec.profile.idle_min * minute {
            if rec.profile.delete_finished && !a.needs_you && due == 0 {
                let write = self.boxes.advance(rec, |r| r.phase = Phase::Deleting);
                return Ok(write.await.map(drop)?);
            }
            return self.to_sleep(rec, "", false).await;
        }
        // Further, while something works, by as much as it would run alone.
        let run = rec.profile.run_min * minute;
        if busy && !over && ends - now < run / 2 && ends < rec.cap {
            let by = run.min(rec.cap - now).max(1000);
            // First, so that nothing it runs is uncounted when this process ends here.
            self.boxes.write(id, |r| r.ends = now + by).await?;
            let by = Duration::from_millis(by as u64);
            match retrying(|| d.extend(&rec.name, by)).await {
                Ok(at) => {
                    let at = ms_of(at);
                    self.boxes.write(id, |r| r.ends = at).await?;
                }
                Err(e) => {
                    tracing::info!("sandbox {id}: {e}");
                    if time_over {
                        return self
                            .to_sleep(rec, "The provider won't extend its run time.", true)
                            .await;
                    }
                }
            }
        } else if time_over {
            return self.to_sleep(rec, "Reached max run time.", true).await;
        }
        Ok(())
    }

    /// With `stop` what works in it is stopped for that.
    async fn to_sleep(&self, rec: &Record, why: &str, stop: bool) -> Stepped<()> {
        let write = self.boxes.advance(rec, |r| {
            r.phase = Phase::Sleeping;
            r.stop = stop;
            why.clone_into(&mut r.why);
        });
        write.await?;
        Ok(())
    }

    /// Its host does not answer. A box runs on without this process, so this only helps.
    async fn box_silent(
        self: &Arc<Self>,
        rec: &Record,
        d: &dyn Driver,
        now: i64,
    ) -> Stepped<Option<Duration>> {
        let id = rec.workspace.as_str();
        let pace = self.boxes.pace();
        let silent = self.boxes.silent_for(id, now);
        self.boxes.say(id, "Can't reach its host");
        if rec.ends != 0 && now >= rec.ends.min(rec.cap) {
            self.to_sleep(rec, "Reached max run time.", true).await?;
            return Ok(Some(Duration::ZERO));
        }
        if silent > SILENT.min(pace.minute * 2) {
            self.boxes.heard(id);
            let run = Duration::from_millis((rec.ends - now).max(60_000) as u64);
            let artifact = self.box_artifact(rec, d).await;
            match provision::wake(d, &rec.name, run, artifact.as_ref()).await {
                Ok(dial) => self.open_box(rec, &dial.address)?,
                Err(e) => tracing::info!("sandbox {id}: {e}"),
            }
        } else if let Ok(dial) = d.connect(&rec.name).await {
            self.open_box(rec, &dial.address)?;
        }
        Ok(Some(pace.look))
    }

    /// Keeps what is shown of it when it does not run.
    async fn refresh_box(&self, rec: &Record, s: &Services) -> Stepped<()> {
        let key = rec.key();
        self.boxes.heard(&rec.workspace);
        let asked = tokio::time::timeout(ASK, s.questions.list_pending_questions()).await;
        let questions = own_questions(asked.unwrap_or(Ok(Vec::new())).unwrap_or_default());
        let Some(r) = self.remote(&key) else {
            return Ok(());
        };
        let rows: Vec<Workspace> = {
            let rows = r.rows.lock();
            rows.workspaces.clone()
        };
        // What it made is its own only as long as it is no other place's.
        let mine = |w: &&Workspace| {
            is_permanent(&w.id)
                && w.released.is_none()
                && !w.archived
                && !w.is_main
                && w.host_pr_id.is_empty()
                && self.seats.owns(Some(&key), &w.id)
        };
        let mut all: Vec<String> = rows.iter().filter(mine).map(|w| w.id.clone()).collect();
        all.sort_by_key(|w| *w != rec.workspace);
        all.truncate(64);
        let row = rows.iter().find(|w| w.id == rec.workspace && fits(*w));
        let row = row.cloned();
        let title = row
            .as_ref()
            .map_or_else(|| rec.title.clone(), super::super::moves::title);
        let title = line(&title);
        let tree = |w: Option<&Workspace>| {
            w.map(|w| {
                (
                    w.worktree_path.clone(),
                    w.phase.clone(),
                    w.last_error.clone(),
                )
            })
        };
        if all != rec.workspaces && !all.is_empty()
            || questions != rec.questions
            || title != rec.title
            || row.is_some() && tree(row.as_ref()) != tree(rec.row.as_ref())
        {
            let write = self.boxes.write(&rec.workspace, |r| {
                if !all.is_empty() {
                    r.workspaces = all;
                }
                r.questions = questions;
                r.title = title;
                r.row = row.map(stand_in);
            });
            write.await?;
        }
        Ok(())
    }

    /// Its workspace went to another place, or was removed: the box is of no use any more.
    async fn box_moved_on(&self, rec: &Record) -> Stepped<bool> {
        let key = rec.key();
        let id = rec.workspace.as_str();
        if self.is_moving(id) || !rec.delivered {
            return Ok(false);
        }
        let Some(r) = self.remote(&key) else {
            return Ok(false);
        };
        let here = |w: &Workspace| {
            is_permanent(&w.id)
                && w.released.is_none()
                && !w.archived
                && !w.is_main
                && self.seats.owns(Some(&key), &w.id)
        };
        let (left, copies, archived, listed) = {
            let rows = r.rows.lock();
            let left = rows.workspaces.iter().any(here);
            let copies = rows.workspaces.iter().any(|w| w.released.is_some());
            let row = rows.workspaces.iter().find(|w| w.id == id);
            (left, copies, row.is_some_and(|w| w.archived), row.is_some())
        };
        // A copy that has more than was moved is a person's to decide about.
        if left || copies {
            return Ok(false);
        }
        // That it is not there any more is the box's word. A person took it out, or it was put
        // away, which leaves its save.
        let ended = match listed {
            true => archived && (rec.removed || self.saver.keeps(id)),
            false => rec.removed,
        };
        if !self.seats.elsewhere(Some(&key), id) && !ended {
            return Ok(false);
        }
        self.boxes.advance(rec, |r| r.phase = Phase::Gone).await?;
        Ok(true)
    }

    /// A person looks at it: their window or phone shows its chat or watches it.
    fn looked_at(&self, rec: &Record) -> bool {
        let own = |w: &str| rec.workspaces.iter().any(|x| x == w);
        let focus = self.focus.lock();
        let looks = focus
            .values()
            .any(|f| f.app && !f.occluded && (own(&f.chat.0) || own(&f.watched)));
        drop(focus);
        let relayed = self.looks.lock();
        looks
            || relayed
                .as_ref()
                .is_some_and(|f| rec.workspaces.iter().any(|w| f(&rec.key(), w)))
    }

    // ---- saves ----

    async fn marks(&self, rec: &Record) -> Stepped<Vec<SaveMark>> {
        let key = rec.key();
        let s = self.of(&key)?;
        let all = s.saves.list_save_marks().await?;
        let own = |m: &SaveMark| {
            is_permanent(&m.workspace_id) && self.seats.owns(Some(&key), &m.workspace_id)
        };
        Ok(all.into_iter().filter(own).collect())
    }

    /// Whether the store has everything these marks stand for, and they are of everything that is
    /// in the box by this machine's own record.
    fn all_kept(&self, rec: &Record, marks: &[SaveMark]) -> bool {
        let key = rec.key();
        let kept =
            |m: &SaveMark| self.saver.mark(&m.workspace_id) == Some((key.clone(), m.mark.clone()));
        let said = |w: &String| marks.iter().any(|m| m.workspace_id == *w);
        marks.iter().all(kept) && self.owned(rec).iter().all(said) && self.stored(rec)
    }

    /// Whether the store has a save of everything that is in the box.
    pub(super) fn stored(&self, rec: &Record) -> bool {
        let Ok(store) = self.saver.store() else {
            return false;
        };
        let has = |w: &String| matches!(store.newest(w), Ok(Some(_)));
        self.owned(rec).iter().all(has)
    }

    /// Takes the newest save of everything in the box. Answers what no save could carry.
    async fn save_box(self: &Arc<Self>, rec: &Record) -> Stepped<Vec<String>> {
        let key = rec.key();
        let mut left = Vec::new();
        for _ in 0..4 {
            let marks = self.marks(rec).await?;
            left.clear();
            for m in &marks {
                let id = m.workspace_id.as_str();
                let newest = self
                    .saver
                    .store()?
                    .newest(id)
                    .map_err(Error::from_display)?;
                let has = self.saver.mark(id) == Some((key.clone(), m.mark.clone()));
                let saved = match newest.filter(|_| has) {
                    Some(s) => s,
                    None => {
                        let told = |_: i64, _: i64| {};
                        let saved = self.saver.pull(self, &key, id, Some(&told)).await?;
                        self.saver.took(&key, id, saved.clone()).await;
                        saved
                    }
                };
                let skipped = saved.manifest.skipped.iter();
                left.extend(skipped.map(|s| format!("{} ({})", s.path, s.reason)));
            }
            if self.all_kept(rec, &self.marks(rec).await?) {
                return Ok(left);
            }
        }
        Err(Stop::Again("can't confirm everything is backed up".into()))
    }

    // ---- to sleep, and awake ----

    async fn put_box_to_sleep(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        let (d, provider) = self.driver_of(&rec.provider)?;
        let now = now_ms();
        let up = self.reach_box(rec, &*d).await.is_ok();
        let mut unsaved = rec.unsaved;
        // Its end does not wait for a save: the disk is kept.
        let late = rec.ends != 0 && now >= rec.ends.min(rec.cap);
        if up {
            self.boxes.say(id, "Backing up");
            // Nothing begins between the save and the end.
            let held = tokio::time::timeout(SAVING, self.hold_box(rec, rec.stop)).await;
            let held = held.unwrap_or_else(|_| Err(Stop::Again("not responding".into())));
            if let Err(Stop::Off(e)) = &held
                && !rec.stop
                && !late
            {
                tracing::debug!("sandbox {id} stays awake: {e}");
                self.let_box_go(rec).await;
                self.boxes.not_idle(id);
                self.boxes.advance(rec, |r| r.phase = Phase::Up).await?;
                return Ok(());
            }
            let saved = tokio::time::timeout(SAVING, self.save_box(rec)).await;
            unsaved = held.is_err() || !matches!(saved, Ok(Ok(_)));
            if let Ok(s) = self.of(&rec.key()) {
                // What it shows asleep is its last word, not the last lazy read of its rows.
                if let Some(r) = self.remote(&rec.key()) {
                    let rows = r.fetch(&s, super::super::rows::Lists::WORKSPACES);
                    let _ = tokio::time::timeout(ASK, rows).await;
                }
                self.refresh_box(rec, &s).await?;
            }
            self.fault("sbx:saved").await;
        }
        self.boxes.say(id, "Going to sleep");
        self.close_box(rec);
        let slept = provision::sleep(&*d, &rec.name).await;
        match slept {
            Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                return self.box_lost(rec, &provider).await;
            }
            slept => Self::sorted(slept, &provider)?,
        }
        self.fault("sbx:slept").await;
        self.count_run(rec).await?;
        let write = self.boxes.advance(rec, |r| {
            r.phase = Phase::Asleep;
            (r.since, r.ends) = (0, 0);
            r.unsaved = unsaved;
            // What was not saved is fetched once, when it can be.
            r.collected |= !unsaved || late;
            r.keep_until = 0;
            r.stop = false;
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// It stopped by itself: at its time, when it was done, or with its provider.
    async fn box_stopped(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        self.close_box(rec);
        self.count_stopped(rec).await?;
        let before = BEFORE.min(self.boxes.pace().minute);
        let cut = rec.ends != 0 && now_ms() >= rec.ends - before;
        let write = self.boxes.advance(rec, |r| {
            r.phase = Phase::Asleep;
            r.why = match cut {
                true => "Stopped at max run time.".into(),
                false => "Stopped on its own.".into(),
            };
            (r.since, r.ends) = (0, 0);
            // It was last looked at before its end.
            (r.unsaved, r.collected) = (true, false);
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    async fn look_at_sleeper(self: &Arc<Self>, rec: &Record) -> Stepped<Option<Duration>> {
        let id = rec.workspace.as_str();
        let (d, provider) = self.driver_of(&rec.provider)?;
        let mut again = None;
        match d.describe(&rec.name).await {
            Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                self.box_lost(rec, &provider).await?;
                return Ok(Some(Duration::ZERO));
            }
            Err(_) => again = Some(LATER),
            // A crash between the provider's yes and the record.
            Ok(s) if matches!(s.state, State::Running | State::Starting) => {
                tracing::info!("sandbox {id} runs and should not");
                let slept = provision::sleep(&*d, &rec.name).await;
                Self::sorted(slept, &provider)?;
            }
            Ok(s) if s.state == State::Lost => {
                self.box_lost(rec, &provider).await?;
                return Ok(Some(Duration::ZERO));
            }
            _ => {}
        }
        let now = now_ms();
        if rec.unsaved && !rec.collected {
            return match self.boxes.at_limit(id) {
                Some(why) => {
                    self.boxes.write(id, |r| r.why = why).await?;
                    Ok(Some(Duration::from_secs(600)))
                }
                None => {
                    let write = self.boxes.advance(rec, |r| {
                        r.phase = Phase::Waking;
                        (r.collected, r.collecting) = (true, true);
                    });
                    write.await?;
                    Ok(Some(Duration::ZERO))
                }
            };
        }
        if rec.next_due != 0 {
            let due = rec.next_due - now;
            if due > 0 {
                let due = Duration::from_millis(due as u64);
                return Ok(Some(due.min(Duration::from_secs(3600))));
            }
            // What is due is its own word: that gives it its longest run a day, and no more.
            let day = now - rec.auto_from >= 24 * HOUR;
            if !day && rec.auto_ran >= self.cap_of(rec) {
                let why = "Scheduled work is due, but it already ran its max run time on its own today. Waiting for you.";
                if rec.why != why {
                    self.boxes.write(id, |r| r.why = why.into()).await?;
                }
                let left =
                    Duration::from_millis((rec.auto_from + 24 * HOUR - now).max(1000) as u64);
                return Ok(Some(left.min(Duration::from_secs(3600))));
            }
            if self.boxes.at_limit(id).is_none() {
                let write = self.boxes.advance(rec, |r| {
                    r.phase = Phase::Waking;
                    (r.next_due, r.began, r.stop) = (0, 0, false);
                    if day {
                        (r.auto_from, r.auto_ran) = (now, 0);
                    }
                });
                write.await?;
                return Ok(Some(Duration::ZERO));
            }
            return Ok(Some(Duration::from_secs(600)));
        }
        Ok(again)
    }

    /// A start that came to nothing leaves nothing that runs, and what it did run is counted.
    async fn look_at_failed(self: &Arc<Self>, rec: &Record) -> Stepped<Option<Duration>> {
        let id = rec.workspace.as_str();
        if !self.committed(rec) && !self.is_moving(id) {
            self.drop_started(rec).await;
            return Ok(Some(LATER));
        }
        let Ok((d, _)) = self.driver_of(&rec.provider) else {
            return Ok(Some(LATER));
        };
        if !rec.runs() {
            return Ok(None);
        }
        match d.describe(&rec.name).await {
            Ok(s) if matches!(s.state, State::Asleep | State::Lost) => {}
            Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {}
            // Its agent may work; it ends by itself.
            _ => {
                self.count_run(rec).await?;
                return Ok(Some(LATER));
            }
        }
        self.count_stopped(rec).await?;
        let write = self.boxes.advance(rec, |r| (r.since, r.ends) = (0, 0));
        write.await?;
        Ok(None)
    }

    /// Whether a machine is a sandbox that does not exist any more.
    pub(in crate::router) fn leaves_deleted_box(&self, key: &str) -> bool {
        let rec = self.boxes.of_machine(key);
        rec.is_some_and(|r| matches!(r.phase, Phase::Deleted | Phase::Lost))
    }

    /// Whether nothing of a box can run any more, so that its workspace may go on from its save
    /// somewhere else; an error says why not.
    pub(in crate::router) async fn box_is_over(&self, key: &str) -> Result<bool> {
        let Some(rec) = self.boxes.of_machine(key) else {
            return Ok(true);
        };
        if matches!(rec.phase, Phase::Deleted | Phase::Lost | Phase::Gone) {
            return Ok(true);
        }
        if self.remote(key).is_some_and(|r| r.connected()) {
            return Ok(false);
        }
        let found = match self.driver_of(&rec.provider) {
            Ok((d, _)) => tokio::time::timeout(ASK, d.describe(&rec.name)).await,
            Err(_) => Ok(Err(driver::Error::transient(""))),
        };
        let provider = self.boxes.provider(&rec.provider).unwrap_or_default().name;
        match found {
            Ok(Ok(s)) => match s.state {
                State::Lost => {}
                State::Asleep => {
                    return Err(Error::new(
                        "The sandbox is asleep. Move the workspace instead (that wakes it).",
                    ));
                }
                _ => {
                    return Err(Error::new(
                        "The sandbox is still running. Move the workspace, or put the sandbox to sleep first.",
                    ));
                }
            },
            Ok(Err(driver::Error::NotFound(_) | driver::Error::Gone(_))) => {}
            // It ends by itself at its end, whoever is there.
            _ if rec.runs() && now_ms() < rec.ends => {
                return Err(Error::new(format!(
                    "Can't reach {provider}, and the sandbox may keep running for {}. After that, the workspace can continue from its backup.",
                    recur_services::api::span_words((rec.ends - now_ms()).max(60_000)),
                )));
            }
            _ => {}
        }
        Ok(true)
    }

    /// Its workspace goes on from its save, without it.
    pub(in crate::router) async fn leave_box(&self, key: &str) -> Result<()> {
        let Some(rec) = self.boxes.of_machine(key) else {
            return Ok(());
        };
        if matches!(rec.phase, Phase::Deleted | Phase::Lost | Phase::Gone) {
            return Ok(());
        }
        self.close_box(&rec);
        let counted = self.count_stopped(&rec).await;
        counted.map_err(|e| match e {
            Stop::Again(why) | Stop::Off(why) => Error::new(why),
        })?;
        let write = self.boxes.advance(&rec, |r| {
            r.phase = Phase::Lost;
            r.why = "Not responding. The workspace continued from its backup.".into();
            // What is on its disk is nobody's to throw away unseen, also what came since this
            // was last told.
            r.left = r.unsaved || r.runs();
            (r.since, r.ends) = (0, 0);
        });
        write.await.map(drop)
    }

    /// A workspace goes from a sandbox that sleeps: it has to let go itself.
    pub(in crate::router) async fn wake_to_leave(self: &Arc<Self>, key: &str) -> Result<()> {
        match self.boxed_asleep(key) {
            true => self.awake(key).await,
            false => Ok(()),
        }
    }

    /// Whether a machine is a sandbox that does not run, or is on its way there or back.
    pub(in crate::router) fn boxed_asleep(&self, key: &str) -> bool {
        use Phase as P;
        let rec = self.boxes.of_machine(key);
        rec.is_some_and(|r| {
            matches!(
                r.phase,
                P::Sleeping | P::Asleep | P::Waking | P::Deleting | P::Deleted
            )
        })
    }

    /// For a person's action, or what was due. Whether this is what has it wake.
    pub(super) async fn wake_box(self: &Arc<Self>, id: &str) -> Result<bool> {
        let rec = self.boxes.record(id);
        let rec = rec.ok_or_else(|| Error::new("sandbox not found"))?;
        if !matches!(rec.phase, Phase::Asleep | Phase::Deleted) {
            self.boxes.nudge(id);
            return Ok(false);
        }
        let mut wakes = false;
        {
            let _one = self.boxes.starting.lock().await;
            let made = matches!(rec.phase, Phase::Deleted);
            let limit = self.boxes.at_limit(id);
            let limit = limit.or_else(|| made.then(|| self.boxes.too_many())?);
            if let Some(why) = limit {
                return Err(Error::new(why));
            }
            let write = self.boxes.write(id, |r| {
                wakes = matches!(r.phase, Phase::Asleep | Phase::Deleted);
                if wakes {
                    r.began = now_ms();
                    r.restoring = r.phase == Phase::Deleted;
                    r.phase = Phase::Waking;
                    r.why.clear();
                    (r.collecting, r.stop) = (false, false);
                    if r.name.is_empty() {
                        r.name = box_name();
                        r.asked = false;
                    }
                }
            });
            write.await?;
        }
        self.boxes.not_idle(id);
        self.boxes.person(id, now_ms());
        self.boxes.nudge(id);
        Ok(wakes)
    }

    /// For a port a person opened, also where another process is the Manager.
    pub(in crate::router) async fn wake_for_port(self: &Arc<Self>, key: &str) -> Result<()> {
        if let Some(r) = self.boxes.of_machine(key) {
            self.boxes.person(&r.workspace, now_ms());
            return self.awake(key).await;
        }
        let view = self.boxes.view();
        let Some(b) = view.boxes.iter().find(|b| b.machine == key && b.wakes()) else {
            return Ok(());
        };
        self.manager_sandbox_action(&b.workspace_id, SandboxAction::Wake)
            .await?;
        let mut changed = self.managed_watch();
        let until = tokio::time::Instant::now() + WAKING;
        while self.remote(key).is_some_and(|r| !r.connected()) {
            let wait = tokio::time::timeout_at(until, changed.changed());
            if wait.await.is_err() {
                return Err(Error::new("The sandbox didn't wake. Try again."));
            }
        }
        Ok(())
    }

    /// Has a sleeping box run again, or a deleted one be made again from its save.
    async fn raise_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        if rec.restoring {
            return self.make_again(rec).await;
        }
        let (d, provider) = self.driver_of(&rec.provider)?;
        let found = d.describe(&rec.name).await;
        match found {
            Ok(s) if s.state != State::Lost => {}
            Ok(_) | Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                return self.box_lost(rec, &provider).await;
            }
            Err(e) => return Self::sorted(Err(e), &provider),
        }
        // Nobody waits for it longer.
        self.in_time(rec, &*d, WAKING.as_millis() as i64).await?;
        self.boxes.say(id, "Waking");
        let run = self.run_time(rec);
        self.counting(rec).await?;
        self.fault("sbx:wake").await;
        let artifact = self.box_artifact(rec, &*d).await;
        let artifact = artifact.as_ref();
        let woken = match rec.collecting {
            true => provision::wake_quietly(&*d, &rec.name, run, artifact).await,
            false => provision::wake(&*d, &rec.name, run, artifact).await,
        };
        let dial = match woken {
            Err(driver::Error::Gone(_)) => return self.box_lost(rec, &provider).await,
            woken => Self::sorted(woken, &provider)?,
        };
        self.fault("sbx:woken").await;
        self.open_box(rec, &dial.address)?;
        self.box_connects(rec, 60).await?;
        if rec.collecting {
            self.boxes.say(id, "Backing up");
            let saved = tokio::time::timeout(COLLECTING, self.save_box(rec)).await;
            if let Ok(s) = self.of(&rec.key()) {
                let a = tokio::time::timeout(ASK, s.saves.activity()).await;
                let a = a.unwrap_or(Ok(Activity::default())).unwrap_or_default();
                let write = self.boxes.write(id, |r| {
                    (r.needs_you, r.next_due) = (a.needs_you, a.next_due.max(0));
                    r.finished = !a.needs_you;
                });
                write.await?;
            }
            let write = self.boxes.advance(rec, |r| {
                r.phase = Phase::Sleeping;
                r.collecting = false;
                r.unsaved = !matches!(saved, Ok(Ok(_)));
            });
            write.await?;
            return Ok(());
        }
        let ends = d.describe(&rec.name).await.ok().and_then(|s| s.expires);
        self.boxes.heard(id);
        self.boxes.not_idle(id);
        let write = self.boxes.advance(rec, |r| {
            up_or_back_to_sleep(r);
            r.ends = ends.map_or(r.ends, ms_of);
            r.unsaved = true;
            r.collected = false;
            r.finished = false;
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// How long a box runs alone.
    pub(super) fn run_time(&self, rec: &Record) -> Duration {
        let minutes = rec.profile.run_min.min(rec.profile.cap_min).max(1);
        let ms = minutes * self.boxes.pace().minute;
        let left = match rec.runs() {
            true => rec.cap - now_ms(),
            false => self.cap_of(rec) - if rec.by_itself() { rec.auto_ran } else { 0 },
        };
        Duration::from_millis(ms.min(left).max(60_000) as u64)
    }

    /// The longest it runs at a stretch.
    fn cap_of(&self, rec: &Record) -> i64 {
        let minutes = rec.profile.cap_min.max(rec.profile.run_min);
        (minutes * self.boxes.pace().minute).max(60_000)
    }

    /// Writes that it runs from now on, before it does.
    pub(super) async fn counting(&self, rec: &Record) -> Stepped<()> {
        let now = now_ms();
        let run = self.run_time(rec).as_millis() as i64;
        let cap = self.cap_of(rec);
        let write = self.boxes.write(&rec.workspace, |r| {
            if r.since == 0 {
                (r.since, r.counted) = (now, now);
                let left = if r.by_itself() { cap - r.auto_ran } else { cap };
                r.cap = now + left.max(run);
            }
            r.ends = now + run;
        });
        write.await?;
        Ok(())
    }

    /// Whatever it is started or woken for: a box that takes longer is put to sleep.
    pub(super) async fn in_time(&self, rec: &Record, d: &dyn Driver, most: i64) -> Stepped<()> {
        if !rec.runs() || now_ms() < rec.cap.min(rec.since.saturating_add(most)) {
            return Ok(());
        }
        self.close_box(rec);
        match provision::sleep(d, &rec.name).await {
            Ok(()) | Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {}
            Err(e) => return Err(Stop::Again(e.to_string())),
        }
        self.count_run(rec).await?;
        let write = self.boxes.advance(rec, |r| (r.since, r.ends) = (0, 0));
        write.await?;
        Err(Stop::Off(
            "Wasn't ready in time and was put to sleep. Try again.".into(),
        ))
    }

    /// Adds to the month what it ran since this was last done.
    async fn count_run(&self, rec: &Record) -> Stepped<()> {
        self.count_until(rec, now_ms()).await
    }

    /// The same of one that stopped by itself, at its end at the latest.
    async fn count_stopped(&self, rec: &Record) -> Stepped<()> {
        self.count_until(rec, rec.ran_until(now_ms())).await
    }

    async fn count_until(&self, rec: &Record, now: i64) -> Stepped<()> {
        let Some(rec) = self.boxes.record(&rec.workspace) else {
            return Ok(());
        };
        let more = now - rec.counted;
        if !rec.runs() || more < 60_000 && rec.phase == Phase::Up {
            return Ok(());
        }
        {
            let mut c = self.boxes.config.lock();
            *c.used.entry(month(now)).or_default() += more.max(0);
        }
        self.boxes.save_config().await?;
        let write = self.boxes.write(&rec.workspace, |r| {
            r.ran += more.max(0);
            if r.by_itself() {
                r.auto_ran += more.max(0);
            }
            r.counted = now;
        });
        write.await?;
        Ok(())
    }

    // ---- gone ----

    /// Its provider does not have it any more.
    async fn box_lost(self: &Arc<Self>, rec: &Record, provider: &str) -> Stepped<()> {
        let id = rec.workspace.as_str();
        self.close_box(rec);
        self.count_stopped(rec).await?;
        let saved = self.saver.keeps(id);
        let write = self.boxes.advance(rec, |r| {
            r.phase = match r.unsaved || !saved {
                true => Phase::Lost,
                // Nothing is lost: it goes on from its save.
                false => Phase::Deleted,
            };
            r.why = match (r.unsaved, saved) {
                (false, true) => format!("{provider} no longer has this sandbox. Everything is backed up."),
                (true, true) => {
                    format!("{provider} no longer has this sandbox. Changes after its latest backup are lost.")
                }
                (_, false) => format!("{provider} no longer has this sandbox."),
            };
            (r.since, r.ends) = (0, 0);
            r.name.clear();
            r.asked = false;
            r.collecting = false;
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// Deletes a box once everything in it is in the store, or a person let go of the rest.
    async fn delete_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        let (d, provider) = self.driver_of(&rec.provider)?;
        let sure = rec.discard || !rec.unsaved && !rec.runs() && self.stored(rec);
        if !sure {
            let found = match d.describe(&rec.name).await {
                Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                    return self.box_lost(rec, &provider).await;
                }
                found => Self::sorted(found, &provider),
            };
            match found {
                Ok(s) if s.state == State::Running => self.reach_box(rec, &*d).await?,
                Ok(s) if s.state == State::Asleep && rec.collecting => {
                    return Err(Stop::Off(
                        "Not deleted: it didn't respond when woken to back up its latest state."
                            .into(),
                    ));
                }
                Ok(s) if s.state == State::Asleep => {
                    // Its disk has what no save has: it runs once more for that.
                    self.boxes.say(id, "Waking to back up");
                    self.counting(rec).await?;
                    self.boxes.write(id, |r| r.collecting = true).await?;
                    let run = Duration::from_secs(600);
                    let artifact = self.box_artifact(rec, &*d).await;
                    let woken =
                        provision::wake_quietly(&*d, &rec.name, run, artifact.as_ref()).await;
                    let dial = Self::sorted(woken, &provider)?;
                    self.open_box(rec, &dial.address)?;
                }
                Ok(_) => return Err(Stop::Again("Still starting or stopping".into())),
                Err(e) => return Err(e),
            }
            self.box_connects(rec, 60).await?;
            self.boxes.say(id, "Backing up");
            let saving = async {
                self.hold_box(rec, rec.stop).await?;
                self.save_box(rec).await
            };
            let saved = tokio::select! {
                saved = saving => saved,
                () = self.discarded(id) => return Ok(()),
            };
            let left = match saved {
                Ok(left) => left,
                Err(Stop::Off(e) | Stop::Again(e)) => {
                    self.let_box_go(rec).await;
                    self.boxes.write(id, |r| r.unsaved = true).await?;
                    return Err(Stop::Off(format!(
                        "Not deleted: can't back up its latest state: {e}"
                    )));
                }
            };
            if !left.is_empty() {
                self.let_box_go(rec).await;
                let what = left.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                let write = self.boxes.advance(rec, |r| {
                    r.phase = Phase::Sleeping;
                    r.collecting = false;
                    r.why = format!("Kept, not deleted: the backup skipped {what}.");
                });
                write.await?;
                return Ok(());
            }
            self.boxes.write(id, |r| r.unsaved = false).await?;
            self.fault("sbx:kept").await;
        }
        if !rec.discard && rec.delivered && !self.stored(rec) {
            return Err(Stop::Off("Not deleted: no backup exists.".into()));
        }
        self.boxes.say(id, "Deleting");
        self.close_box(rec);
        let gone = retrying(|| d.delete(&rec.name)).await;
        Self::sorted(gone, &provider)?;
        self.fault("sbx:deleted").await;
        self.count_run(rec).await?;
        let saved = self.saver.keeps(id);
        let write = self.boxes.advance(rec, |r| {
            r.phase = match saved || !r.delivered {
                true => Phase::Deleted,
                false => Phase::Gone,
            };
            (r.since, r.ends) = (0, 0);
            (r.discard, r.asked, r.unsaved) = (false, false, false);
            r.collecting = false;
            r.name.clear();
            r.why.clear();
            r.finished = true;
            r.questions.clear();
            (r.needs_you, r.next_due) = (false, 0);
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// Nothing new begins in it while its last save is taken.
    async fn hold_box(&self, rec: &Record, stop: bool) -> Stepped<()> {
        let s = self.of(&rec.key())?;
        let wait = if stop { 20_000 } else { 1000 };
        for w in &self.owned(rec) {
            let held = s.saves.quiesce(w, stop, wait, HOLD).await;
            if let Err(e) = held {
                return Err(Stop::Off(match e.message == recur_domain::HOLD_WAITS {
                    true => "an agent is working in it".into(),
                    false => e.message,
                }));
            }
        }
        Ok(())
    }

    /// A person let go of what it has, while its save is waited for.
    async fn discarded(&self, id: &str) {
        while self.boxes.record(id).is_some_and(|r| !r.discard) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// What of it is still its own.
    pub(super) fn owned(&self, rec: &Record) -> Vec<String> {
        let key = rec.key();
        let mut all = rec.workspaces.clone();
        if !all.contains(&rec.workspace) {
            all.push(rec.workspace.clone());
        }
        // One that is not listed is still its own while no other place has it.
        all.retain(|w| !self.seats.elsewhere(Some(&key), w));
        all
    }

    async fn let_box_go(&self, rec: &Record) {
        if let Ok(s) = self.of(&rec.key()) {
            for w in &rec.workspaces {
                let _ = s.saves.unquiesce(w).await;
            }
        }
    }

    /// Nothing of it is left to be seen, and its box goes.
    async fn clear_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        self.close_box(rec);
        if rec.asked && !rec.name.is_empty() && !rec.left {
            let (d, provider) = self.driver_of(&rec.provider)?;
            let gone = retrying(|| d.delete(&rec.name)).await;
            Self::sorted(gone, &provider)?;
        }
        self.count_run(rec).await?;
        if let Some(r) = self.remote(&rec.key()) {
            Arc::clone(self).forget_machine(r).await?;
        }
        self.boxes.forget(&rec.workspace).await;
        Ok(())
    }

    /// What was made for a start that came to nothing.
    pub(super) async fn drop_started(self: &Arc<Self>, rec: &Record) {
        self.close_box(rec);
        // As it is by now: it may have been asked for since.
        let Some(rec) = self.boxes.record(&rec.workspace) else {
            return;
        };
        let none = !rec.asked || rec.name.is_empty();
        if none && !rec.runs() {
            return;
        }
        let deleted = none
            || match self.driver_of(&rec.provider) {
                Ok((d, _)) => retrying(|| d.delete(&rec.name)).await.is_ok(),
                Err(_) => false,
            };
        let _ = self.count_stopped(&rec).await;
        let write = self.boxes.write(&rec.workspace, |r| {
            if deleted {
                r.asked = false;
                (r.since, r.ends) = (0, 0);
                r.name = box_name();
            }
        });
        let _ = write.await;
    }

    // ---- its connection ----

    pub(super) fn open_box(&self, rec: &Record, address: &str) -> Stepped<()> {
        let at = target(address).map_err(Stop::from)?;
        let Some(r) = self.remote(&rec.key()) else {
            return Err(Stop::Off("its machine was removed".into()));
        };
        let token = self.secret(&rec.machine).unwrap_or_default();
        r.aim(Some((at, token)));
        Ok(())
    }

    /// Has the connection of a running box be there, after a start of this process.
    async fn reach_box(&self, rec: &Record, d: &dyn Driver) -> Stepped<()> {
        if self.remote(&rec.key()).is_some_and(|r| r.connected()) {
            return Ok(());
        }
        let dial = d.connect(&rec.name).await;
        let dial = dial.map_err(|e| Stop::Again(e.to_string()))?;
        self.open_box(rec, &dial.address)?;
        self.box_connects(rec, 30).await
    }

    pub(super) fn close_box(&self, rec: &Record) {
        if let Some(r) = self.remote(&rec.key()) {
            r.aim(None);
        }
    }

    pub(super) async fn box_connects(&self, rec: &Record, secs: u64) -> Stepped<()> {
        let key = rec.key();
        let mut changed = self.managed_watch();
        let until = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let r = self.remote(&key);
            if r.as_ref().is_some_and(|r| r.connected()) {
                // Its lists say what is in it.
                if let Some(r) = r
                    && let Ok(s) = r.services()
                {
                    let all = r.fetch(&s, super::super::rows::Lists::ALL);
                    let _ = tokio::time::timeout(LATER, all).await;
                }
                return Ok(());
            }
            let wait = tokio::time::timeout_at(until, changed.changed());
            if wait.await.is_err() {
                return Err(Stop::Again("Its host isn't responding yet".into()));
            }
        }
    }

    // ---- what nobody has a record of ----

    /// Looks for boxes of this Manager that it has no record of.
    pub(super) async fn sweep_boxes(self: &Arc<Self>) {
        let _one = self.boxes.sweeping.lock().await;
        let providers = self.boxes.config.lock().providers.clone();
        // What is deleted while a provider answers may be in its answer.
        let listed = self.boxes.orphans.lock().clone();
        let own: HashSet<(String, String)> = {
            let jobs = self.boxes.jobs.lock();
            let records = jobs.values().map(|j| &j.record);
            let name = |r: &Record| (r.provider.clone(), r.name.clone());
            records.map(name).collect()
        };
        let mut found = Vec::new();
        for p in providers {
            let Ok((d, name)) = self.driver_of(&p.id) else {
                continue;
            };
            let all = match d.list().await {
                Ok(all) => all,
                Err(e) => {
                    tracing::debug!("{name}: {e}");
                    let old = self.boxes.orphans.lock();
                    found.extend(old.iter().filter(|o| o.provider == p.id).cloned());
                    continue;
                }
            };
            for b in all {
                let running = matches!(b.state, State::Running | State::Starting);
                if self.knows_box(&p.id, &b.id) {
                    if running {
                        self.boxes.nudge_sleeper(&b.id);
                    }
                    continue;
                }
                if own.contains(&(p.id.clone(), b.id.clone())) {
                    continue;
                }
                let check = b.id == recur_runners::vercel::live::NAME;
                if check && self.boxes.live.lock().get(&p.id).is_some_and(|l| l.running) {
                    continue;
                }
                if check || b.id.starts_with(PREPARE) {
                    // Nothing of a person's was ever in it.
                    if let Err(e) = d.delete(&b.id).await {
                        tracing::info!("{name}: {}: {e}", b.id);
                    }
                    continue;
                }
                // It may have work that is nowhere else, so it is not deleted; it costs nothing
                // more.
                let slept = !running || provision::sleep(&*d, &b.id).await.is_ok();
                let label = b.labels.iter().find(|(k, _)| k == "workspace");
                found.push(SandboxOrphan {
                    provider: p.id.clone(),
                    running: !slept,
                    label: label.map(|(_, v)| v.clone()).unwrap_or_default(),
                    name: b.id,
                });
            }
        }
        let changed = {
            let mut orphans = self.boxes.orphans.lock();
            let among = |all: &[SandboxOrphan], o: &SandboxOrphan| {
                let same = |x: &SandboxOrphan| x.provider == o.provider && x.name == o.name;
                all.iter().any(same)
            };
            found.retain(|o| !among(&listed, o) || among(&orphans, o));
            let changed = *orphans != found;
            *orphans = found;
            changed
        };
        if changed {
            self.publish_sandboxes();
        }
    }

    pub(super) fn knows_box(&self, provider: &str, name: &str) -> bool {
        let jobs = self.boxes.jobs.lock();
        let is = |p: &str, n: &str| p == provider && n == name;
        let known = jobs.values().any(|j| {
            let r = &j.record;
            is(&r.provider, &r.name) || r.leaving.as_ref().is_some_and(|o| is(&o.provider, &o.name))
        });
        drop(jobs);
        let c = self.boxes.config.lock();
        known || c.prepared.iter().any(|p| p.making == name)
    }
}

impl Boxes {
    /// One that runs and should not is looked at.
    fn nudge_sleeper(&self, name: &str) {
        let jobs = self.jobs.lock();
        let all = jobs.values().filter(|j| j.record.name == name);
        for j in all.filter(|j| j.record.phase == Phase::Asleep) {
            j.wake.notify_one();
        }
    }

    /// Since when nothing works in it and nobody looks, in ms.
    fn idle_for(&self, id: &str, now: i64) -> i64 {
        let mut idle = self.idle.lock();
        now - *idle.entry(id.to_owned()).or_insert(now)
    }

    fn not_idle(&self, id: &str) {
        self.idle.lock().remove(id);
    }

    fn person(&self, id: &str, now: i64) {
        self.person.lock().insert(id.to_owned(), now);
    }

    fn person_at(&self, id: &str) -> i64 {
        self.person.lock().get(id).copied().unwrap_or(0)
    }

    fn silent_for(&self, id: &str, now: i64) -> i64 {
        let mut silent = self.silent.lock();
        now - *silent.entry(id.to_owned()).or_insert(now)
    }

    fn heard(&self, id: &str) {
        self.silent.lock().remove(id);
    }
}

pub(super) fn ms_of(t: std::time::SystemTime) -> i64 {
    let since = t.duration_since(std::time::SystemTime::UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as i64)
}

/// Boxes that snapshots are made in.
pub(super) const PREPARE: &str = "p-";

pub(super) fn box_name() -> String {
    format!("s-{}", random_hex(5))
}

pub(super) fn provider_item(id: &str) -> String {
    format!("sandbox-provider:{id}")
}

fn fits(v: &impl serde::Serialize) -> bool {
    serde_json::to_vec(v).is_ok_and(|j| j.len() <= MAX_SAID)
}

/// A row for when its machine does not say it.
fn stand_in(mut w: Workspace) -> Workspace {
    w.host_pr_id.clear();
    w.schedule_id.clear();
    w
}

/// As the machine itself calls them.
fn own_questions(mut all: Vec<UserQuestion>) -> Vec<UserQuestion> {
    all.retain(|q| is_permanent(&q.workspace_id) && fits(q));
    for q in &mut all {
        q.id = recur_domain::bare_id(&q.id).to_owned();
    }
    all.truncate(16);
    all
}
