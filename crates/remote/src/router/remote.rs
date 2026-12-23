//! One machine: its connection, its last rows, and what it is told about this window.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use recur_domain::Settings;
use recur_domain::insights::InsightsReport;
use recur_services::events::MachinesChanged;
use recur_services::machines::{Machine, MachineState, is_ssh_name};
use recur_services::{AppEvent, Error, Result, Services};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::rows::{self, Lists, Rows};
use super::{Focus, Router, WINDOW};
use crate::client::{Aim, ConnState, Dial, Incoming, RemoteClient, Target};
use crate::model_proxy::ModelProxy;
use crate::place::Place;
use crate::ports::Agents;
use crate::protocol::{ManagedMachine, View, line};

/// Events come in bursts; one refresh serves them.
const SETTLE: Duration = Duration::from_millis(100);
/// How far a list may lag while events keep the views up to date.
const LAZY: Duration = Duration::from_secs(3);
/// How soon a list call asks the machine again for a list no event announces.
const REVALIDATE: Duration = Duration::from_secs(2);
/// How long an Insights report stands before the next look asks again.
const REPORT_AGE: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(5);
const CATCH_UP: Duration = Duration::from_secs(2);

/// Rows of one list of a sandbox.
const MAX_OWN: usize = 200;

/// The start of the previous period, the start and the end.
type Range = (i64, i64, i64);

/// A machine as saved on this client.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Saved {
    /// The host's permanent id.
    pub id: String,
    pub name: String,
    /// Empty for a machine that connects by itself.
    #[serde(default)]
    pub target: String,
    /// This device's id on the host; the host's here when it connects by itself.
    pub device: String,
    /// What ssh calls it, when its address does not say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
    /// It is this client's Manager.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manager: bool,
    /// The Manager may run things on this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offer: bool,
    /// It connects to this machine by itself, as this paired device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dialed: bool,
    /// It is a sandbox: what joins the one project it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// The Recur it last said that it runs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app: String,
}

/// How a machine is reached.
pub(super) enum Reach {
    Direct,
    Dialed(Arc<Incoming>),
    /// Through this client's Manager, which has this key.
    Via(String),
    /// A sandbox: where it is while it runs.
    Box(watch::Sender<Aim>),
}

pub(super) struct Remote {
    pub key: String,
    pub reach: Reach,
    pub place: Arc<Place>,
    pub saved: Mutex<Saved>,
    pub rows: Mutex<Rows>,
    client: Mutex<Option<Arc<RemoteClient>>>,
    token: Mutex<String>,
    state: Mutex<MachineState>,
    /// The terminals this process's clients stream; a new connection starts with none.
    pub attached: Mutex<BTreeSet<(u64, String)>>,
    work: Mutex<Work>,
    /// Saved one after the other, so that the last is the newest.
    saving: tokio::sync::Mutex<()>,
    /// How often it was asked for since the list on its way was.
    learning: AtomicUsize,
    insights: Mutex<Option<(Range, Instant, InsightsReport)>>,
    /// The focus moved.
    wake: Notify,
    /// There are lists to reload.
    dirty: Notify,
    stop: CancellationToken,
    path: PathBuf,
    router: Weak<Router>,
}

#[derive(Default)]
struct Work {
    refresh: Lists,
    /// Lists that can wait, and those read meanwhile.
    lazy: Lists,
    served: Lists,
    /// Events to publish once the lists they announce are here.
    after: Vec<AppEvent>,
    /// Say that the lists were reloaded, changed or not.
    announce: bool,
    asked: [Option<Instant>; 16],
}

/// What a client looks at, as one connection was told.
#[derive(Default, PartialEq)]
struct Told {
    app: bool,
    chat: (u64, String, String),
    app_chat: (u64, Option<String>),
    occluded: bool,
    watched: String,
}

impl Remote {
    pub fn new(router: &Arc<Router>, key: String, saved: Saved, via: Option<String>) -> Arc<Self> {
        let path = router.rows_path(&key);
        let rows = Rows::load(&path);
        let seats = Arc::clone(&router.seats);
        if saved.sandbox.is_some() {
            seats.is_box(&key);
        }
        let place = Place::new(key.clone(), seats);
        let reach = match via {
            Some(manager) => Reach::Via(manager),
            None if saved.sandbox.is_some() => Reach::Box(watch::Sender::new(None)),
            None if saved.dialed => Reach::Dialed(Arc::default()),
            None => Reach::Direct,
        };
        place.set_names(rows.names.clone());
        place.seats.cached(&key, rows.seats());
        Arc::new(Self {
            key,
            reach,
            place: Arc::new(place),
            rows: Mutex::new(rows),
            saved: Mutex::new(saved),
            client: Mutex::default(),
            token: Mutex::default(),
            state: Mutex::new(MachineState::Connecting),
            attached: Mutex::default(),
            work: Mutex::default(),
            saving: tokio::sync::Mutex::default(),
            learning: AtomicUsize::new(0),
            insights: Mutex::default(),
            wake: Notify::new(),
            dirty: Notify::new(),
            stop: CancellationToken::new(),
            path,
            router: Arc::downgrade(router),
        })
    }

    pub fn machine(&self) -> Machine {
        let saved = self.saved.lock();
        let ssh = match Target::parse(&saved.target) {
            Ok(t @ Target::Ssh { .. }) => t.ssh_name().unwrap_or_default(),
            _ => saved.ssh.clone(),
        };
        Machine {
            key: self.key.clone(),
            name: saved.name.clone(),
            target: Target::shown(&saved.target),
            // A Manager says it, of its own machines.
            ssh: Some(ssh).filter(|s| is_ssh_name(s)).unwrap_or_default(),
            state: self.state.lock().clone(),
            manager: saved.manager,
            dialed: saved.dialed,
            sandbox: saved.sandbox.is_some(),
            app: saved.app.clone(),
            via: match &self.reach {
                Reach::Via(key) => key.clone(),
                _ => String::new(),
            },
        }
    }

    /// This process is the one that manages it.
    pub fn managed_here(&self) -> bool {
        !matches!(self.reach, Reach::Via(_)) && !self.saved.lock().manager
    }

    pub fn is_sandbox(&self) -> bool {
        self.saved.lock().sandbox.is_some()
    }

    /// Where a sandbox is from now on, and the token it knows; `None` while it does not run.
    pub fn aim(&self, to: Aim) {
        if let Reach::Box(at) = &self.reach {
            at.send_if_modified(|at| {
                let changed = *at != to;
                *at = to;
                changed
            });
        }
    }

    /// What a box says that is not its own business is dropped: it is for one project and its
    /// workspace, and its settings are what it was given.
    fn keep_own(&self, join: &str, given: &Settings, rows: &mut Rows) {
        // Whose code it has is not for it to say, also when an agent made its remote a fork.
        rows.projects.sort_by_key(|p| p.join_key != join);
        rows.projects.truncate(1);
        for p in &mut rows.projects {
            join.clone_into(&mut p.join_key);
        }
        rows.groups.clear();
        rows.app_chats.clear();
        rows.schedules.clear();
        let seats = &self.place.seats;
        let own =
            |id: &str| recur_domain::is_permanent(id) && !seats.elsewhere(Some(&self.key), id);
        rows.prs
            .retain(|p| seats.placed_at(&self.key, &p.workspace_id));
        rows.inbox.retain(|i| own(&i.workspace_id));
        rows.permissions.retain(|p| own(&p.workspace_id));
        rows.questions.retain(|q| own(&q.workspace_id));
        rows.workspaces.truncate(MAX_OWN);
        rows.prs.truncate(MAX_OWN);
        rows.inbox.truncate(MAX_OWN);
        rows.permissions.truncate(MAX_OWN);
        rows.questions.truncate(MAX_OWN);
        if let Some(briefs) = &mut rows.briefing.workspaces {
            briefs.retain(|b| own(&b.workspace_id));
        }
        if let Some(known) = rows.known.take() {
            rows.known = Some(Arc::new(recur_services::machines::Known {
                settings: given.clone(),
                ..(*known).clone()
            }));
        }
    }

    /// What this machine gave a box of its settings.
    async fn given(&self) -> Settings {
        let mut given = Settings::default();
        if let Some(router) = self.router.upgrade() {
            let mine = router.local.settings.get_settings().await;
            super::sandboxes::start::carry_settings(&mine.unwrap_or_default(), &mut given);
        }
        given
    }

    pub fn via_manager(&self) -> bool {
        matches!(self.reach, Reach::Via(_))
    }

    /// As this process's clients are told.
    pub fn managed(&self) -> ManagedMachine {
        let (m, id) = (self.machine(), self.saved.lock().id.clone());
        let count = self.client.lock().as_ref().map(|c| {
            let status = c.status();
            let s = status.borrow();
            (s.connections, s.resyncs)
        });
        let (connections, resyncs) = count.unwrap_or_default();
        ManagedMachine {
            id,
            name: m.name,
            target: m.target,
            ssh: m.ssh,
            dialed: m.dialed,
            sandbox: self.saved.lock().sandbox.clone(),
            app: m.app,
            state: m.state,
            connections,
            resyncs,
        }
    }

    pub fn router(&self) -> Option<Arc<Router>> {
        self.router.upgrade()
    }

    pub fn token(&self) -> Option<String> {
        Some(self.token.lock().clone())
    }

    /// Whether its calls go over the connection of `client`.
    pub fn uses(&self, client: &RemoteClient) -> bool {
        self.client
            .lock()
            .as_ref()
            .is_some_and(|c| c.shares(client))
    }

    /// Ends the connection, for good until it is made again.
    pub fn close_client(&self, why: &str) {
        if let Some(c) = self.client.lock().take() {
            c.close();
        }
        self.set_state(MachineState::Refused(why.to_owned()));
    }

    pub fn connected(&self) -> bool {
        *self.state.lock() == MachineState::Connected
    }

    /// It knows this device no more, or speaks another protocol.
    pub fn refused(&self) -> bool {
        matches!(*self.state.lock(), MachineState::Refused(_))
    }

    pub fn client(&self) -> Result<Arc<RemoteClient>> {
        self.client
            .lock()
            .clone()
            .ok_or_else(|| match &*self.state.lock() {
                MachineState::Offline(e) | MachineState::Refused(e) => Error::new(e.clone()),
                _ => Error::new(format!("{} is not connected", self.saved.lock().name)),
            })
    }

    pub fn services(&self) -> Result<Services> {
        Ok(self.client()?.services())
    }

    /// For one of this process's clients.
    pub fn as_viewer(&self, viewer: u64) -> Result<Services> {
        let client = self.client()?;
        Ok(match viewer {
            WINDOW => client.services(),
            v => client.for_viewer(v).services(),
        })
    }

    /// Connects with `token`, replacing an earlier connection.
    pub fn connect(self: &Arc<Self>, handle: &tokio::runtime::Handle, token: String) {
        let saved = self.saved.lock().clone();
        let dial = match &self.reach {
            Reach::Via(_) => return,
            Reach::Dialed(incoming) => Dial::From(Arc::clone(incoming)),
            Reach::Box(at) => Dial::When(at.subscribe()),
            Reach::Direct => match Target::parse(&saved.target) {
                Ok(target) => Dial::To(target),
                Err(e) => return self.set_state(MachineState::Refused(e.message)),
            },
        };
        self.token.lock().clone_from(&token);
        let view = if saved.manager { View::All } else { View::Own };
        let machine = Some((saved.id.clone(), Arc::clone(&self.place)));
        let client = RemoteClient::start(handle, dial, token, machine, view);
        let me = Arc::downgrade(self);
        if saved.manager {
            let (me, managed) = (me.clone(), client.managed());
            handle.spawn(super::managing::follow(me, managed));
        } else {
            client.tap(Box::new(move |name, data, viewer| {
                let Some(me) = me.upgrade() else { return };
                if let Some(router) = me.router.upgrade() {
                    router.relay_event(&me.key, name, data, viewer);
                }
            }));
        }
        self.adopt(handle, client);
        if saved.manager
            && let Some(router) = self.router.upgrade()
        {
            router.reach_managed(self);
            router.update_offer();
        }
    }

    /// Uses `client` from now on.
    pub fn adopt(self: &Arc<Self>, handle: &tokio::runtime::Handle, client: Arc<RemoteClient>) {
        let me = Arc::downgrade(self);
        client.services().events().forward(move |ev| {
            let Some(me) = me.upgrade() else {
                return false;
            };
            me.received(ev.clone());
            true
        });
        if let Some(router) = self.router.upgrade()
            && let Some(saved) = router.saved_reads(self)
        {
            client.answer_from(saved);
        }
        if let Some(router) = self.router.upgrade()
            && let Some(waker) = router.waker(self)
        {
            client.wake_with(waker);
        }
        if let Some(old) = self.client.lock().replace(Arc::clone(&client)) {
            old.close();
        }
        handle.spawn(Arc::clone(self).follow(Arc::clone(&client)));
        if matches!(self.reach, Reach::Box(_)) {
            handle.spawn(Arc::clone(self).run_agents(Arc::clone(&client)));
        }
        handle.spawn(Arc::clone(self).refresher(client));
    }

    /// A sandbox's agents sign their model requests here: streams that wait in it carry its
    /// CLIs' model connections to the model proxy (`docs/places.md`, Sandboxes).
    async fn run_agents(self: Arc<Self>, client: Arc<RemoteClient>) {
        let proxy = loop {
            let r = self.router.upgrade();
            if let Some(p) = r.and_then(|r| r.boxes.model.get().cloned()) {
                break p;
            }
            tokio::select! {
                () = self.stop.cancelled() => return,
                () = tokio::time::sleep(RETRY) => {}
            }
            if !self.is_current(&client) {
                return;
            }
        };
        let done = self.stop.child_token();
        tracing::info!("model streams: parking in {}", self.key);
        let streams: Vec<_> = (0..MODEL_STREAMS)
            .map(|_| {
                let (client, p, done) = (Arc::clone(&client), Arc::clone(&proxy), done.clone());
                let (key, router) = (self.key.clone(), self.router.clone());
                tokio::spawn(model_streams(client, p, done, key, router))
            })
            .collect();
        while self.is_current(&client) && !done.is_cancelled() {
            tokio::select! {
                () = done.cancelled() => break,
                () = tokio::time::sleep(RETRY) => {}
            }
        }
        tracing::info!("model streams: stopped for {}", self.key);
        done.cancel();
        for s in streams {
            let _ = s.await;
        }
    }

    pub fn close(&self) {
        self.stop.cancel();
        if let Some(c) = self.client.lock().take() {
            c.close();
        }
    }

    pub fn set_state(&self, state: MachineState) {
        let state = match state {
            MachineState::Offline(e) => MachineState::Offline(line(&e)),
            MachineState::Refused(e) => MachineState::Refused(line(&e)),
            state => state,
        };
        let changed = std::mem::replace(&mut *self.state.lock(), state.clone()) != state;
        if changed {
            let direct = !self.via_manager() && !self.saved.lock().manager;
            let moved = direct && self.place.seats.direct(&self.key, self.connected());
            self.announce(moved, false);
            if moved && let Some(router) = self.router.upgrade() {
                router.moved();
            }
        }
    }

    pub fn announce(&self, rows: bool, missed: bool) {
        if let Some(r) = self.router.upgrade() {
            r.managed_changed();
            r.publish(AppEvent::MachinesChanged(MachinesChanged {
                machine: self.key.clone(),
                rows,
                missed,
                ..Default::default()
            }));
        }
    }

    /// Reloads lists while this client is the machine's.
    async fn refresher(self: Arc<Self>, client: Arc<RemoteClient>) {
        let services = client.services();
        // From the first of what waits, however much comes after it.
        let mut lazily = None;
        loop {
            let (now, lazy) = {
                let work = self.work.lock();
                (work.refresh != Lists::NONE, work.lazy != Lists::NONE)
            };
            let wait = match (now && self.connected(), lazy && self.connected()) {
                (true, _) => Some(SETTLE),
                (false, true) => {
                    let by = *lazily.get_or_insert_with(|| Instant::now() + LAZY);
                    Some(by.saturating_duration_since(Instant::now()))
                }
                _ => None,
            };
            let due = async {
                match wait {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.stop.cancelled() => return,
                // More work may have come that is due sooner.
                () = self.dirty.notified(), if wait != Some(SETTLE) => continue,
                () = due => {}
            }
            if !self.is_current(&client) {
                return;
            }
            if self.connected() {
                lazily = None;
                self.refresh(&services).await;
            }
        }
    }

    fn is_current(&self, client: &Arc<RemoteClient>) -> bool {
        self.client
            .lock()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, client))
    }

    /// Follows the connection: its state and what it is told.
    async fn follow(self: Arc<Self>, client: Arc<RemoteClient>) {
        let mut status = client.status();
        let mut seen = (0, 0);
        let mut told = BTreeMap::new();
        loop {
            let (state, now) = {
                let s = status.borrow_and_update();
                // A managed machine's is in the Manager's list.
                if let (Some(host), false) = (&s.host, matches!(self.reach, Reach::Via(_))) {
                    self.saved.lock().app = line(&host.app);
                }
                (s.state.clone(), (s.connections, s.resyncs))
            };
            let connected = state == ConnState::Connected;
            let behind = connected && now != seen;
            if behind {
                if now.0 != seen.0 {
                    told.clear();
                    self.attach_again();
                }
                seen = now;
                let mut work = self.work.lock();
                work.refresh = Lists::ALL;
                work.announce = true;
                drop(work);
                if let Some(router) = self.router.upgrade() {
                    router.managed_changed();
                    if self.managed_here() {
                        let (router, key) = (Arc::clone(&router), self.key.clone());
                        let handle = router.handle.clone();
                        // Once its lists say which workspaces are its own.
                        handle.spawn(async move {
                            tokio::time::sleep(CATCH_UP).await;
                            router.catch_up(&key).await;
                        });
                    }
                }
            }
            match state {
                ConnState::Connecting => self.set_state(MachineState::Connecting),
                ConnState::Connected => self.set_state(MachineState::Connected),
                ConnState::Offline(e) => self.set_state(MachineState::Offline(e)),
                ConnState::Refused(e) => self.set_state(MachineState::Refused(e)),
                ConnState::Closed => return,
            }
            if behind {
                // Also the first time: what views read before that failed. They need not wait for
                // the lists, the slowest of which may take long.
                self.announce(false, true);
            }
            if connected {
                // Lists are read only once the state says so.
                self.dirty.notify_one();
                self.tell(&client, &mut told).await;
            }
            tokio::select! {
                () = self.stop.cancelled() => return,
                r = status.changed() => if r.is_err() { return },
                () = self.wake.notified() => {}
            }
        }
    }

    /// The panes of terminals that were streaming attach again for the replay.
    fn attach_again(&self) {
        let ids = std::mem::take(&mut *self.attached.lock());
        let Some(router) = self.router.upgrade() else {
            return;
        };
        for (viewer, id) in ids {
            router.publish(AppEvent::Term(recur_term::Event::Detached { id, viewer }));
        }
    }

    /// The machine's report for a range, if it has answered; asks for it meanwhile.
    pub fn insights(self: &Arc<Self>, range: Range) -> Option<InsightsReport> {
        let (known, fresh) = {
            let seen = self.insights.lock();
            let seen = seen.as_ref().filter(|(r, ..)| *r == range);
            (
                seen.map(|(_, _, v)| v.clone()),
                seen.is_some_and(|(_, at, _)| at.elapsed() < REPORT_AGE),
            )
        };
        if !fresh
            && self.connected()
            && let Ok(s) = self.services()
            && let Some(router) = self.router.upgrade()
        {
            let (me, old) = (Arc::clone(self), known.clone());
            router.handle.spawn(async move {
                let Ok(v) = s.insights.insights(range.0, range.1, range.2).await else {
                    return;
                };
                let changed = old.as_ref() != Some(&v);
                *me.insights.lock() = Some((range, Instant::now(), v));
                if changed && let Some(router) = me.router.upgrade() {
                    router.publish(AppEvent::MachinesChanged(MachinesChanged {
                        machine: me.key.clone(),
                        report: true,
                        ..Default::default()
                    }));
                }
            });
        }
        known
    }

    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Asks for `lists`, and publishes `then` once they are here.
    pub fn reload(&self, lists: Lists, then: Option<AppEvent>) {
        {
            let mut work = self.work.lock();
            work.refresh = work.refresh.and(lists);
            work.after.extend(then);
        }
        self.dirty.notify_one();
    }

    fn reload_lazily(&self, lists: Lists) {
        let mut work = self.work.lock();
        work.lazy = work.lazy.and(lists);
        drop(work);
        self.dirty.notify_one();
    }

    /// The last known rows of `list`.
    pub fn read<T>(&self, list: Lists, f: impl FnOnce(&Rows) -> T) -> T {
        {
            let mut work = self.work.lock();
            if work.lazy.has(list) {
                work.served = work.served.and(list);
            }
        }
        f(&self.rows.lock())
    }

    /// A list was read that no event announces: ask again, unless that just happened.
    pub fn revalidate(&self, list: Lists) {
        if !self.connected() {
            return;
        }
        {
            let mut work = self.work.lock();
            let at = &mut work.asked[list.index()];
            if at.is_some_and(|t| t.elapsed() < REVALIDATE) {
                return;
            }
            *at = Some(Instant::now());
            work.refresh = work.refresh.and(list);
        }
        self.dirty.notify_one();
    }

    async fn refresh(&self, services: &Services) {
        let (lists, served, after, announce) = {
            let mut work = self.work.lock();
            let lists = work.refresh.take().and(work.lazy.take());
            let served = work.served.take();
            for (i, at) in work.asked.iter_mut().enumerate() {
                if lists.has_index(i) {
                    *at = Some(Instant::now());
                }
            }
            (
                lists,
                served,
                std::mem::take(&mut work.after),
                std::mem::take(&mut work.announce),
            )
        };
        let (changed, failed) = self.fetch(services, lists).await;
        if failed != Lists::NONE {
            // A lost connection reloads everything; this is for a call that failed on its own.
            let me = self.router.upgrade().and_then(|r| r.remote(&self.key));
            tokio::spawn(async move {
                tokio::time::sleep(RETRY).await;
                if let Some(me) = me.filter(|m| m.connected()) {
                    me.reload(failed, None);
                }
            });
        }
        if let Some(router) = self.router.upgrade() {
            after.into_iter().for_each(|ev| router.publish(ev));
        }
        match announce {
            true => self.announce(true, false),
            // Events carry the rest.
            false
                if changed.has(Lists::PROJECTS.and(Lists::GROUPS).and(Lists::APP_CHATS))
                    || changed.has(Lists::SCHEDULES.and(Lists::DOCK).and(Lists::KNOWN))
                    || changed.has(served) =>
            {
                self.announce(true, false);
            }
            false if changed.has(Lists::BRIEFING) => {
                if let Some(router) = self.router.upgrade() {
                    router.publish(AppEvent::BriefingUpdated(Default::default()));
                }
            }
            false => {}
        }
    }

    /// Reads `lists` from the machine. The projects come first: they say what the rest is called.
    pub async fn fetch(&self, services: &Services, lists: Lists) -> (Lists, Lists) {
        let (first, rest) = lists.split(Lists::PROJECTS);
        let (places, rest) = rest.split(Lists::WORKSPACES);
        let first = self.fetch_part(services, first).await;
        let places = async {
            let read = self.fetch_part(services, places).await;
            // A start must know where each is, however slow the other lists are.
            if read.0 != Lists::NONE {
                self.save().await;
            }
            read
        };
        let (places, rest) = futures::join!(places, self.fetch_part(services, rest));
        // Whoever asked: the next read sees nothing new, and a start must have it.
        if first.0.and(rest.0) != Lists::NONE {
            self.save().await;
        }
        let both = |f: fn(&(Lists, Lists)) -> Lists| f(&first).and(f(&places)).and(f(&rest));
        (both(|r| r.0), both(|r| r.1))
    }

    async fn fetch_part(&self, services: &Services, lists: Lists) -> (Lists, Lists) {
        if lists == Lists::NONE {
            return (Lists::NONE, Lists::NONE);
        }
        let join = self.saved.lock().sandbox.clone();
        let join = match join {
            Some(join) => Some((join, self.given().await)),
            None => None,
        };
        let asked = self.place.seats.now();
        let (c, f) = match &join {
            None => rows::fetch(services, &self.rows, lists, &|_| {}).await,
            Some((join, given)) => {
                let own = |rows: &mut Rows| self.keep_own(join, given, rows);
                rows::fetch(services, &self.rows, lists, &own).await
            }
        };
        if lists.has(Lists::WORKSPACES) && !f.has(Lists::WORKSPACES) {
            let moved = {
                let rows = self.rows.lock();
                let seats = &self.place.seats;
                seats.listed(Some(&self.key), asked, rows.seats())
            };
            // The same rows, of another place now.
            if moved {
                self.announce(true, false);
            }
            // A workspace may have its pull request here now.
            if (moved || c.has(Lists::WORKSPACES))
                && let Some(router) = self.router.upgrade()
            {
                router.rejoin();
            }
            if let Some(router) = self.router.upgrade() {
                router.moved();
            }
            if let Some(router) = self.router.upgrade() {
                router.placed(self).await;
                if self.managed_here() {
                    let rows = self.rows.lock().workspaces.clone();
                    router.saves_listed(&self.key, &rows).await;
                }
            }
        }
        if c.has(Lists::PROJECTS.and(Lists::PRS))
            && let Some(router) = self.router.upgrade()
        {
            router.rejoin();
        }
        (c, f)
    }

    /// Brings the machine up to date with what this process's clients look at.
    async fn tell(&self, client: &Arc<RemoteClient>, told: &mut BTreeMap<u64, Told>) {
        let Some(router) = self.router.upgrade() else {
            return;
        };
        let want: BTreeMap<u64, Told> = {
            let focus = router.focus.lock();
            let share = |(v, f): (&u64, &Focus)| (*v, self.share(&router, *v, f));
            focus.iter().map(share).collect()
        };
        let several = {
            let s = client.status();
            let s = s.borrow();
            s.host.as_ref().is_some_and(|h| h.view.is_some())
        };
        let gone: Vec<u64> = told
            .keys()
            .filter(|v| !want.contains_key(v))
            .copied()
            .collect();
        for v in gone {
            told.remove(&v);
            client.for_viewer(v).drop_viewer().await;
        }
        for (viewer, want) in want {
            if viewer == WINDOW {
                self.tell_one(client, want, told.entry(viewer).or_default())
                    .await;
            } else if several && (told.contains_key(&viewer) || want != Told::default()) {
                let client = client.for_viewer(viewer);
                self.tell_one(&client, want, told.entry(viewer).or_default())
                    .await;
            }
        }
    }

    async fn tell_one(&self, client: &Arc<RemoteClient>, want: Told, told: &mut Told) {
        let s = client.services();
        if want.app != told.app && client.set_app_focused(want.app).await.is_ok() {
            told.app = want.app;
        }
        if want.occluded != told.occluded
            && s.workspaces
                .set_chat_ui_occluded(want.occluded)
                .await
                .is_ok()
        {
            told.occluded = want.occluded;
        }
        if want.chat != told.chat
            && s.workspaces
                .set_workspace_chat_focus(&want.chat.1, &want.chat.2)
                .await
                .is_ok()
        {
            told.chat = want.chat;
        }
        if want.app_chat != told.app_chat
            && s.briefing
                .set_app_chat_focus(
                    want.app_chat.1.is_some(),
                    want.app_chat.1.as_deref().unwrap_or_default(),
                )
                .await
                .is_ok()
        {
            told.app_chat = want.app_chat;
        }
        if want.watched != told.watched && s.workspaces.watch_workspace(&want.watched).await.is_ok()
        {
            told.watched = want.watched;
        }
    }

    fn share(&self, router: &Router, viewer: u64, f: &Focus) -> Told {
        let mine = |id: &str| !id.is_empty() && router.place_of(id).as_ref() == Some(&self.key);
        let chat = mine(&f.chat.0);
        let app_chat = f.app_chat.as_deref().is_some_and(mine);
        let looks = viewer == WINDOW || chat || app_chat || mine(&f.watched);
        Told {
            app: f.app && looks,
            chat: if chat {
                (f.calls, f.chat.0.clone(), f.chat.1.clone())
            } else {
                Default::default()
            },
            app_chat: if app_chat {
                (f.calls, f.app_chat.clone())
            } else {
                Default::default()
            },
            occluded: f.occluded && looks,
            watched: if mine(&f.watched) {
                f.watched.clone()
            } else {
                String::new()
            },
        }
    }

    /// Reads and keeps the workspaces at once, without waiting for lists that are slower.
    fn learn(&self, router: &Arc<Router>) {
        let (Some(me), Ok(services)) = (router.remote(&self.key), self.services()) else {
            return;
        };
        // What is asked for while a list is on its way may be too late for that one.
        let mut asked = 1;
        if me.learning.fetch_add(1, Ordering::SeqCst) > 0 {
            return;
        }
        router.handle.spawn(async move {
            loop {
                me.fetch(&services, Lists::WORKSPACES).await;
                let now = me.learning.fetch_sub(asked, Ordering::SeqCst) - asked;
                if now == 0 {
                    return;
                }
                asked = now;
            }
        });
    }

    async fn save(&self) {
        let _one = self.saving.lock().await;
        let Some(router) = self.router.upgrade() else {
            return;
        };
        let (rows, path) = (self.rows.lock().clone(), self.path.clone());
        // On the router's runtime: a view's call that wrote there polls this on its own executor.
        let saved = router.handle.spawn_blocking(move || rows.save(&path)).await;
        if let Ok(Err(e)) = saved {
            tracing::warn!("{}: {e}", self.path.display());
        }
    }

    fn lists(&self, workspace: &str) -> bool {
        let rows = self.rows.lock();
        rows.workspaces.iter().any(|w| w.id == workspace)
    }

    /// An event of the machine, its ids prefixed, on the connection's own task.
    fn received(&self, ev: AppEvent) {
        let Some(router) = self.router.upgrade() else {
            return;
        };
        use AppEvent as E;
        use Lists as L;
        if self.managed_here() {
            router.save_event(&self.key, &ev);
        }
        router.merged_in_box(&ev);
        let dirty = match &ev {
            // What these announce is read back from a list: first the list, then the event.
            E::InboxUpdated(_) => {
                return self.reload(L::INBOX.and(L::ATTENTION), Some(ev));
            }
            E::BriefingUpdated(_) => return self.reload(L::BRIEFING, Some(ev)),
            E::AttentionUpdated(a) => {
                self.rows.lock().attention = a.counts.clone();
                L::NONE
            }
            E::ResourceUpdated(r) => {
                self.rows.lock().resource = r.clone();
                L::NONE
            }
            // A start without the machine must know where it is.
            E::WorkspaceUpdated(w)
                if recur_domain::is_permanent(&w.workspace_id) && !self.lists(&w.workspace_id) =>
            {
                self.learn(&router);
                L::NONE
            }
            E::WorkspaceUpdated(_)
            | E::WorkspaceDeleted(_)
            | E::WorkspaceRemoved(_)
            | E::EscalationRaised(_)
            | E::EscalationResolved(_) => L::WORKSPACES,
            E::PrUpdated(_) | E::PrRemoved(_) | E::PrsSynced(_) | E::PrComment(_) => L::PRS,
            E::PermissionRequested(_) | E::PermissionResolved(_) => L::PERMISSIONS.and(L::INBOX),
            E::QuestionAsked(_) | E::QuestionAnswered(_) => L::QUESTIONS.and(L::INBOX),
            E::Term(
                ev @ (recur_term::Event::Exit { id, .. } | recur_term::Event::Detached { id, .. }),
            ) => {
                let only = match ev {
                    recur_term::Event::Detached { viewer, .. } => Some(*viewer),
                    _ => None,
                };
                let mut attached = self.attached.lock();
                attached.retain(|(v, t)| t != id || only.is_some_and(|o| o != *v));
                L::NONE
            }
            E::AgentStep(_)
            | E::AgentUpdated(_)
            | E::ArtifactCreated(_)
            | E::ArtifactPresented(_)
            | E::ChatModeChanged(_)
            | E::FindingsUpdated(_)
            | E::GithubBranchRules(_)
            | E::LspExit(_)
            | E::LspMessage(_)
            | E::Notify(_)
            | E::SaveDue(_)
            | E::SessionCompact(_)
            | E::SessionContextUsage(_)
            | E::SessionDelta(_)
            | E::SessionFallback(_)
            | E::SessionNotice(_)
            | E::SessionStep(_)
            | E::SessionThinking(_)
            | E::SessionToolInput(_)
            | E::SessionToolResult(_)
            | E::SessionTurnEnd(_)
            | E::SessionUser(_)
            | E::Term(_)
            | E::WorkspaceChatTab(_)
            | E::WorkspaceEvent(_)
            | E::WorkspaceFileIndex(_)
            | E::WorkspaceFsChanged(_) => L::NONE,
            // Its connection heard of a workspace here that another place has: which is it?
            E::MachinesChanged(_) => {
                return self.reload(L::WORKSPACES, None);
            }
            E::BundlesChanged | E::SettingsUpdated => {
                return self.reload(L::KNOWN, None);
            }
            // The machine's own providers and window.
            E::AppFocused(_)
            | E::AppOpen(_)
            | E::AppReady
            | E::CursorInstall(_)
            | E::FilesDropped(_)
            | E::MenuAction(_)
            | E::MenuState(_)
            | E::MenuThemeState(_)
            | E::MenuThemes(_)
            | E::NotificationOpen(_)
            | E::ProviderUsage(_)
            | E::SystemTheme(_)
            | E::UpdaterCheck
            | E::Updater(_)
            | E::UpdaterUserRestart
            | E::WindowTitlebarDblclick => return,
        };
        if dirty != L::NONE {
            self.reload_lazily(dirty);
        }
        if let Some(ev) = router.pr_event(Some(&self.place), ev) {
            router.publish(ev);
        }
    }
}

/// The `Agents::Model` streams that wait in each box for a connection. A CLI starting up opens a
/// burst of them, and each one it uses is made again a round trip later.
const MODEL_STREAMS: usize = 8;
/// How long one waits unused before it is made again.
const PARKED_FOR: Duration = Duration::from_secs(120);

/// Keeps one stream waiting in the box, and hands each that a CLI there takes to `proxy`, until
/// `done`. Its GitHub requests are signed only while its network reaches GitHub.
async fn model_streams(
    client: Arc<RemoteClient>,
    proxy: Arc<ModelProxy>,
    done: CancellationToken,
    key: String,
    router: Weak<Router>,
) {
    use tokio::io::AsyncBufReadExt as _;
    let mut said = String::new();
    while !done.is_cancelled() {
        // Opened before the connection is all there, a stream can be lost without an answer.
        let connected = tokio::select! {
            () = done.cancelled() => return,
            c = client.connected() => c,
        };
        if let Err(e) = connected {
            let why = format!("not connected: {}", e.message);
            if why != said {
                tracing::info!("model streams: {key}: {why}");
                said = why;
            }
        }
        let (mine, theirs) = tokio::io::duplex(crate::ports::WINDOW);
        let (c, stop) = (Arc::clone(&client), CancellationToken::new());
        let unused = stop.clone();
        let carried =
            tokio::spawn(async move { c.carry_agents(Agents::Model, theirs, stop).await });
        let mut mine = tokio::io::BufReader::new(mine);
        // One that a box lost track of is ended and made again, so it never stops taking.
        let (taken, waited) = tokio::select! {
            () = done.cancelled() => return carried.abort(),
            () = tokio::time::sleep(PARKED_FOR) => (false, true),
            b = mine.fill_buf() => (b.is_ok_and(|b| !b.is_empty()), false),
        };
        if taken {
            tracing::debug!("model streams: {key}: one was taken");
            said.clear();
            let p = Arc::clone(&proxy);
            let lend = router.upgrade().is_some_and(|r| r.boxes.lends_github(&key));
            tokio::spawn(async move { p.serve(mine, lend).await });
            continue;
        }
        unused.cancel();
        drop(mine);
        let why = match carried.await {
            // It waited long enough, or a CLI took it and went away: the next one waits at once.
            _ if waited => continue,
            Ok(Ok(())) => continue,
            Ok(Err(e)) => e,
            Err(e) => e.to_string(),
        };
        if why != said {
            tracing::info!("model streams: {key}: a stream did not wait there: {why}");
            said = why;
        }
        // Not connected, or the box has no tunnel: nothing to wait in.
        tokio::select! {
            () = done.cancelled() => return,
            () = tokio::time::sleep(RETRY) => {}
        }
    }
}
