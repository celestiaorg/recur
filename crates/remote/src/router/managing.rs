//! Being a Manager and having one (`docs/places.md`, Manager).
//!
//! A Manager serves each of its machines to the apps that use it as that machine speaks: an app's
//! router merges them with what it has itself, and leaves out what it has already. A phone gets
//! this router's own merged services instead.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use recur_domain::{Place, machine_key};
use recur_services::api::{
    PlaceConflict, ProjectSetup, SandboxStart, SaveStatus, SavesOverview, WorkspaceMove, sandbox_of,
};
use recur_services::machines::{Machine, MachineState, Manager};
use recur_services::{Error, Result, Services};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use super::Router;
use super::remote::{Reach, Remote, Saved};
use super::rows::{Lists, write_json};
use crate::client::{Incoming, RemoteClient, Target};
use crate::protocol::{DialIn, Managed, ManagedMachine};

/// Connections one machine may open in a minute.
const DIALS: usize = 30;
const MAX_NAME: usize = 64;

/// An event of a machine, whole and in its own ids.
pub(crate) struct RawEvent<'a> {
    pub place: &'a str,
    pub name: &'a str,
    pub data: &'a Value,
    pub viewer: Option<u64>,
}

type Sink = Box<dyn Fn(&RawEvent) -> bool + Send>;
type Paired = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// This machine, offered to the Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offer {
    pub target: Target,
    pub token: String,
    /// This machine's permanent id.
    pub machine: String,
}

#[derive(Default)]
pub(super) struct Relays {
    sinks: Mutex<Vec<Sink>>,
    /// Counts what may change [`Router::managed`].
    changed: watch::Sender<u64>,
    offer: watch::Sender<Option<Offer>>,
    offered: Mutex<Option<MachineState>>,
    /// When each device last opened `/runner`.
    dials: Mutex<HashMap<String, Vec<Instant>>>,
    /// Whether a device is paired with this machine.
    paired: std::sync::OnceLock<Paired>,
}

impl Relays {
    fn paired(&self, device: &str) -> bool {
        self.paired.get().is_none_or(|f| f(device))
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedManaged {
    machines: Vec<ManagedMachine>,
    placed: BTreeMap<String, String>,
}

// ---- as a Manager ----

impl Router {
    /// Hands every event of the managed machines to `f` until it returns false.
    pub(crate) fn on_relay(&self, f: impl Fn(&RawEvent) -> bool + Send + 'static) {
        self.relays.sinks.lock().push(Box::new(f));
    }

    pub(super) fn relay_event(&self, place: &str, name: &str, data: &Value, viewer: Option<u64>) {
        let ev = RawEvent {
            place,
            name,
            data,
            viewer,
        };
        self.relays.sinks.lock().retain(|f| f(&ev));
    }

    pub(crate) fn managed_watch(&self) -> watch::Receiver<u64> {
        self.relays.changed.subscribe()
    }

    pub(super) fn managed_changed(&self) {
        self.relays.changed.send_modify(|n| *n += 1);
    }

    /// The machines this process manages, as its clients are told.
    pub(crate) fn managed(&self) -> Managed {
        let machines = self.remotes().into_iter().filter(|r| r.managed_here());
        let mut placed = self.seats.placed();
        if let Some(own) = self.own_key() {
            placed.extend(
                self.seats
                    .put_here()
                    .into_iter()
                    .map(|id| (id, own.clone())),
            );
        }
        Managed {
            machines: machines.map(|r| r.managed()).collect(),
            placed,
            moves: self.mover.moves(),
            sandboxes: self.boxes.own_view(),
        }
    }

    /// The connection of a managed machine.
    pub(crate) fn managed_client(&self, key: &str) -> Result<Arc<RemoteClient>> {
        self.remote(key)
            .filter(|r| r.managed_here())
            .ok_or_else(|| Error::new("the Manager does not have that machine"))?
            .client()
    }

    /// Where the connections of a machine that connects by itself go, as the paired `device` it
    /// is. Otherwise why not, and whether trying again can help.
    pub(crate) async fn dialing(
        self: &Arc<Self>,
        device: &str,
        who: &DialIn,
    ) -> std::result::Result<Arc<Incoming>, (String, bool)> {
        let r = self.dialed(device, who).await?;
        match &r.reach {
            Reach::Dialed(incoming) => Ok(Arc::clone(incoming)),
            _ => Err(("this machine is already here".into(), false)),
        }
    }

    async fn dialed(
        self: &Arc<Self>,
        device: &str,
        who: &DialIn,
    ) -> std::result::Result<Arc<Remote>, (String, bool)> {
        let no = |why: &str| Err((why.to_owned(), false));
        {
            let mut dials = self.relays.dials.lock();
            dials.retain(|_, at| at.iter().any(|t| t.elapsed() < Duration::from_secs(60)));
            let at = dials.entry(device.to_owned()).or_default();
            at.retain(|t| t.elapsed() < Duration::from_secs(60));
            if at.len() >= DIALS {
                return Err(("it connects too often; wait a minute".into(), true));
            }
            at.push(Instant::now());
        }
        let Some(key) = machine_key(&who.machine) else {
            return no("that is not a machine id");
        };
        if Some(&key) == self.own_key().as_ref() {
            return no("that is this machine");
        }
        // One device is one machine, and the other way around: nothing else proves the id.
        for r in self.remotes() {
            let saved = r.saved.lock();
            if saved.dialed && saved.device == device && saved.id != who.machine {
                return no("this device was another machine before; pair it again");
            }
        }
        let known = self
            .remote(&key)
            .filter(|r| !matches!(r.reach, Reach::Via(_)));
        if let Some(r) = known {
            {
                let mut saved = r.saved.lock();
                if saved.id != who.machine {
                    return no("this machine's id is taken");
                }
                if !saved.dialed {
                    let why = format!("{} is already here at {}", saved.name, saved.target);
                    return Err((why, false));
                }
                if saved.device != device {
                    if self.relays.paired(&saved.device) {
                        return no("another device is this machine here; remove that one first");
                    }
                    // Paired again after it was revoked.
                    device.clone_into(&mut saved.device);
                } else if r.client().is_ok() {
                    return Ok(Arc::clone(&r));
                }
            }
            let _ = self.save_machines().await;
            r.connect(&self.handle, String::new());
            return Ok(r);
        }
        let saved = Saved {
            id: who.machine.clone(),
            name: machine_name(&who.name, &key),
            device: device.to_owned(),
            dialed: true,
            ..Saved::default()
        };
        self.drop_via(&key);
        let r = Remote::new(self, key, saved, None);
        self.machines.write().push(Arc::clone(&r));
        r.connect(&self.handle, String::new());
        r.announce(true, false);
        if let Err(e) = self.save_machines().await {
            return Err((e.message, true));
        }
        Ok(r)
    }

    /// Devices were revoked: their machines' connections close too.
    pub fn revoked(&self) {
        for r in self.remotes() {
            let gone = {
                let saved = r.saved.lock();
                saved.dialed && !self.relays.paired(&saved.device)
            };
            if gone {
                r.close_client("It is not paired any more. Pair it again on that machine.");
            }
        }
    }

    /// Tells this router which devices are paired here.
    pub fn set_paired(&self, f: impl Fn(&str) -> bool + Send + Sync + 'static) {
        let _ = self.relays.paired.set(Box::new(f));
    }
}

// ---- placement ----

impl Router {
    fn placement_path(&self) -> PathBuf {
        self.opts.data_dir.join("placement.json")
    }

    pub(super) fn load_placement(&self) {
        if let Ok(bytes) = std::fs::read(self.placement_path()) {
            match serde_json::from_slice(&bytes) {
                Ok(record) => self.seats.load(record),
                Err(e) => tracing::error!("{}: {e}", self.placement_path().display()),
            }
        }
    }

    pub(super) async fn save_placement(&self) {
        let _turn = self.saving.lock().await;
        let Some(record) = self.seats.take_dirty() else {
            return;
        };
        self.managed_changed();
        let path = self.placement_path();
        let saved = tokio::task::spawn_blocking(move || write_json(&path, &record)).await;
        if let Ok(Err(e)) = saved {
            tracing::error!("{}: {e}", self.placement_path().display());
        }
    }

    /// Records that this process put a workspace at `place` (a machine's key, or this one's), as
    /// the owner of `generation`. From now on it is there, whatever others claim.
    pub async fn place_workspace(
        &self,
        workspace_id: &str,
        place: &str,
        generation: i64,
    ) -> Result<()> {
        let at = (self.own_key().as_deref() != Some(place)).then_some(place);
        self.seats.put(workspace_id, at, generation);
        self.save_placement().await;
        if self.remote(place).is_none() {
            drop(self.local_workspaces().await);
        }
        // One that has it too is told ([`Router::placed`]).
        for r in self.remotes() {
            if r.key == place || self.seats.lists(Some(&r.key), workspace_id) {
                r.reload(Lists::WORKSPACES, None);
            }
        }
        self.moved();
        self.nudge_boxes();
        Ok(())
    }

    /// A machine listed its workspaces: keeps what that says, and tells it which of them were
    /// put elsewhere while it was away.
    pub(super) async fn placed(self: &Arc<Self>, r: &Remote) {
        self.save_placement().await;
        if !r.managed_here() || !r.connected() {
            return;
        }
        // Only what this process did: another's claim is no reason to stop work there.
        let behind: Vec<(String, String, i64)> = {
            let rows = r.rows.lock();
            let theirs = rows.workspaces.iter().filter(|w| w.released.is_none());
            theirs
                .filter_map(|w| {
                    let rec = self.seats.record(&w.id).filter(|rec| rec.put)?;
                    let at = match rec.at() {
                        Some(at) => at.to_owned(),
                        None => self.own_key()?,
                    };
                    let elsewhere = at != r.key && rec.generation > w.generation;
                    elsewhere.then(|| (w.id.clone(), at, rec.generation))
                })
                .collect()
        };
        for (id, place, generation) in behind {
            let Ok(s) = r.services() else { return };
            let to = Place {
                name: self.name_of(&place),
                machine: place,
            };
            match s.saves.supersede(&id, &to, generation).await {
                Ok(true) => r.reload(Lists::WORKSPACES, None),
                Ok(false) => tracing::warn!("{id}: {} has a newer claim", r.key),
                Err(e) => tracing::warn!("{id}: {e}"),
            }
        }
    }
}

// ---- with a Manager ----

/// Follows what the Manager says its machines are.
pub(super) async fn follow(
    manager: Weak<Remote>,
    mut managed: watch::Receiver<Option<Arc<Managed>>>,
) {
    loop {
        if managed.changed().await.is_err() {
            return;
        }
        let Some(m) = managed.borrow_and_update().clone() else {
            continue;
        };
        let Some((remote, router)) = manager
            .upgrade()
            .and_then(|r| Some((r.clone(), r.router()?)))
        else {
            return;
        };
        router.manager_says(&remote, &m).await;
    }
}

impl Router {
    fn managed_path(&self) -> PathBuf {
        self.opts.data_dir.join("managed.json")
    }

    pub(super) fn manager_remote(&self) -> Option<Arc<Remote>> {
        let all = self.remotes();
        all.into_iter()
            .find(|r| r.saved.lock().manager && !matches!(r.reach, Reach::Via(_)))
    }

    /// The machines the Manager last named, before it is connected.
    pub(super) fn load_managed(self: &Arc<Self>) {
        let Some(manager) = self.manager_remote() else {
            return;
        };
        let Ok(bytes) = std::fs::read(self.managed_path()) else {
            return;
        };
        let saved: SavedManaged = serde_json::from_slice(&bytes).unwrap_or_default();
        self.show_managed(&manager, &saved.machines);
        self.seats.told(self.others(saved.placed));
    }

    /// What is on this machine, whatever the Manager says, is not here as another's.
    fn others(&self, mut placed: BTreeMap<String, String>) -> BTreeMap<String, String> {
        let own = self.own_key();
        placed.retain(|_, key| Some(&*key) != own.as_ref() && self.remote(key).is_some());
        placed
    }

    pub(super) async fn manager_says(self: &Arc<Self>, manager: &Arc<Remote>, m: &Managed) {
        if !self.is_manager(manager) {
            return;
        }
        let rows = self.show_managed(manager, &m.machines);
        let moved = self.seats.told(self.others(m.placed.clone()));
        self.mover.told(&m.moves);
        self.boxes.told(&m.sandboxes);
        if rows || moved {
            self.rejoin();
            manager.announce(true, false);
        }
        let machine = |m: &ManagedMachine| {
            let mut m = m.clone();
            if let Some(r) = machine_key(&m.id).and_then(|k| self.remote(&k)) {
                m.ssh.clone_from(&r.saved.lock().ssh);
            }
            m
        };
        let saved = SavedManaged {
            machines: m.machines.iter().map(machine).collect(),
            placed: m.placed.clone(),
        };
        let path = self.managed_path();
        let _ = tokio::task::spawn_blocking(move || write_json(&path, &saved)).await;
    }

    fn is_manager(&self, r: &Arc<Remote>) -> bool {
        self.manager_remote().is_some_and(|m| Arc::ptr_eq(&m, r))
    }

    /// Shows the Manager's machines, but not this one and none it is connected to itself. True
    /// when that added or removed one.
    fn show_managed(self: &Arc<Self>, manager: &Arc<Remote>, list: &[ManagedMachine]) -> bool {
        let own = self.own_key();
        let mut changed = false;
        let mut keys = Vec::new();
        for m in list {
            let Some(key) = machine_key(&m.id).filter(|k| Some(k) != own.as_ref()) else {
                continue;
            };
            keys.push(key.clone());
            let known = self.remote(&key);
            if let Some(r) = &known {
                if matches!(r.reach, Reach::Via(_)) {
                    let mut saved = r.saved.lock();
                    let ssh = std::mem::take(&mut saved.ssh);
                    *saved = via(m);
                    if !ssh.is_empty() {
                        saved.ssh = ssh;
                    }
                }
                continue;
            }
            let r = Remote::new(self, key, via(m), Some(manager.key.clone()));
            self.machines.write().push(Arc::clone(&r));
            changed = true;
        }
        let gone: Vec<String> = self
            .remotes()
            .into_iter()
            .filter(|r| matches!(r.reach, Reach::Via(_)) && !keys.contains(&r.key))
            .map(|r| r.key.clone())
            .collect();
        for key in gone {
            changed |= self.drop_via(&key);
        }
        self.reach_managed(manager);
        changed
    }

    /// Connects the machines behind the Manager over its connection.
    pub(super) fn reach_managed(&self, manager: &Remote) {
        let Ok(client) = manager.client() else { return };
        for r in self.remotes() {
            if matches!(&r.reach, Reach::Via(key) if *key == manager.key) && !r.uses(&client) {
                let id = r.saved.lock().id.clone();
                r.adopt(&self.handle, client.facet(&id, Arc::clone(&r.place)));
            }
        }
    }

    /// Removes a machine that is here through the Manager, with its rows.
    pub(super) fn drop_via(&self, key: &str) -> bool {
        let Some(r) = self
            .remote(key)
            .filter(|r| matches!(r.reach, Reach::Via(_)))
        else {
            return false;
        };
        self.machines.write().retain(|m| m.key != key);
        r.close();
        self.seats.forget(key);
        let path = self.rows_path(key);
        self.handle.spawn(async move {
            let _ = tokio::fs::remove_file(path).await;
        });
        true
    }

    pub(super) fn the_manager(&self) -> Option<Manager> {
        let r = self.manager_remote()?;
        let offer = r.saved.lock().offer;
        Some(Manager {
            key: r.key.clone(),
            offer,
            offered: self
                .relays
                .offered
                .lock()
                .clone()
                .unwrap_or(MachineState::Connecting),
        })
    }

    /// The services of the Manager, when this client has one.
    pub(super) fn at_manager(&self) -> Result<Option<Services>> {
        self.manager_remote().map(|r| r.services()).transpose()
    }

    pub(crate) fn offer(&self) -> watch::Receiver<Option<Offer>> {
        self.relays.offer.subscribe()
    }

    pub(crate) fn set_offered(&self, state: Option<MachineState>) {
        let changed = {
            let mut s = self.relays.offered.lock();
            let changed = *s != state;
            *s = state;
            changed
        };
        if changed && let Some(m) = self.manager_remote() {
            m.announce(false, false);
        }
    }

    /// Publishes whether this machine is offered, and to whom.
    pub(super) fn update_offer(&self) {
        let offer = self.manager_remote().and_then(|r| {
            let saved = r.saved.lock().clone();
            Some(Offer {
                target: Target::parse(&saved.target).ok().filter(|_| saved.offer)?,
                token: r.token().filter(|t| !t.is_empty())?,
                machine: self.opts.machine_id.clone()?,
            })
        });
        if offer.is_none() {
            *self.relays.offered.lock() = None;
        }
        self.relays.offer.send_if_modified(|o| {
            let changed = *o != offer;
            *o = offer;
            changed
        });
    }

    pub(super) async fn use_manager(
        self: Arc<Self>,
        target: String,
        code: String,
        offer: bool,
    ) -> Result<Machine> {
        self.no_manager()?;
        self.add_machine(target, code, Some(offer)).await
    }

    fn no_manager(&self) -> Result<()> {
        match self.manager_remote() {
            Some(m) => Err(Error::new(format!(
                "{} is the Manager. Leave it first.",
                m.saved.lock().name
            ))),
            None => Ok(()),
        }
    }

    /// A machine this device is paired with becomes the Manager, as pairing with it again as the
    /// Manager would: a desktop token already reaches `all` and `manager.*`.
    pub(super) async fn use_paired(self: Arc<Self>, key: String, offer: bool) -> Result<Machine> {
        self.no_manager()?;
        let r = self
            .remote(&key)
            .ok_or_else(|| Error::new("no such machine"))?;
        let saved = r.saved.lock().clone();
        if !matches!(r.reach, Reach::Direct) {
            return Err(Error::new(format!("{} cannot be the Manager.", saved.name)));
        }
        let token = r.token().filter(|t| !t.is_empty());
        let Some(token) = token.filter(|_| r.connected()) else {
            return Err(Error::new(format!("{} is not connected.", saved.name)));
        };
        let saved = Saved {
            manager: true,
            offer,
            ..saved
        };
        self.paired(saved, token).await
    }

    pub(super) async fn offer_this(&self, offer: bool) -> Result<()> {
        let r = self
            .manager_remote()
            .ok_or_else(|| Error::new("there is no Manager"))?;
        r.saved.lock().offer = offer;
        // Before it is on disk: turned off is off.
        self.update_offer();
        self.save_machines().await?;
        r.announce(false, false);
        Ok(())
    }

    pub(super) async fn leave(self: Arc<Self>) -> Result<()> {
        let Some(manager) = self.manager_remote() else {
            return Ok(());
        };
        manager.saved.lock().offer = false;
        self.update_offer();
        for r in self.remotes() {
            if matches!(r.reach, Reach::Via(_)) {
                self.drop_via(&r.key);
            }
        }
        self.seats.told(BTreeMap::new());
        self.boxes.told(&Default::default());
        let _ = tokio::fs::remove_file(self.managed_path()).await;
        self.forget_machine(manager).await
    }
}

/// What a machine calls itself, as a name.
pub(super) fn machine_name(name: &str, key: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(MAX_NAME).collect();
    if name.is_empty() {
        return key.to_owned();
    }
    name
}

fn via(m: &ManagedMachine) -> Saved {
    Saved {
        id: m.id.clone(),
        name: machine_name(&m.name, &m.id),
        target: m.target.clone(),
        ssh: m.ssh.clone(),
        dialed: m.dialed,
        sandbox: m.sandbox.clone(),
        app: m.app.clone(),
        ..Saved::default()
    }
}

// ---- manager.* ----

impl Router {
    pub(super) async fn manager_add_machine(&self, target: &str, code: &str) -> Result<String> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        if let Some(s) = self.at_manager()? {
            return s.manager.add_machine(target, code).await;
        }
        Ok(me
            .add_machine(target.to_owned(), code.to_owned(), None)
            .await?
            .key)
    }

    pub(super) async fn manager_rename_machine(&self, machine: &str, name: &str) -> Result<()> {
        recur_services::machines::MachinesService::rename(self, machine, name).await
    }

    pub(super) async fn manager_forget_machine(&self, machine: &str) -> Result<()> {
        recur_services::machines::MachinesService::forget(self, machine).await
    }

    pub(super) async fn manager_retry_machine(&self, machine: &str) -> Result<()> {
        recur_services::machines::MachinesService::retry(self, machine);
        Ok(())
    }

    /// Who says what another has. What a sandbox says of a workspace that was not put there is
    /// nothing to choose about.
    pub(super) fn conflicts(&self) -> Vec<crate::place::Conflict> {
        let mut all = self.seats.conflicts();
        all.retain(|c| !self.is_box(&c.claimant));
        all
    }

    pub(super) async fn manager_list_conflicts(&self) -> Result<Vec<PlaceConflict>> {
        if let Some(s) = self.at_manager()? {
            return s.manager.list_conflicts().await;
        }
        let name = |c: &crate::place::Conflict| {
            let of = |r: &Arc<Remote>| {
                let rows = r.rows.lock();
                let w = rows.workspaces.iter().find(|w| w.id == c.workspace)?;
                Some(
                    [&w.short, &w.branch]
                        .into_iter()
                        .find(|s| !s.is_empty())?
                        .clone(),
                )
            };
            let at = |key: &str| self.remote(key).and_then(|r| of(&r));
            let owner = c.place.as_deref().and_then(at);
            owner.or_else(|| at(&c.claimant)).unwrap_or_default()
        };
        let all = self.conflicts().into_iter();
        Ok(all
            .map(|c| PlaceConflict {
                title: name(&c),
                workspace_id: c.workspace,
                machine: c.place.unwrap_or_default(),
                claimant: c.claimant,
            })
            .collect())
    }

    pub(super) async fn manager_resolve_conflict(
        &self,
        workspace_id: &str,
        machine: &str,
    ) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.resolve_conflict(workspace_id, machine).await;
        }
        let claim = self.conflicts().into_iter().find(|c| {
            c.workspace == workspace_id
                && (c.claimant == machine || c.place.as_deref() == Some(machine))
        });
        let Some(c) = claim else {
            return Err(Error::new("no such conflict"));
        };
        if c.place.is_none() {
            return Err(Error::new("This machine has that workspace."));
        }
        if c.claimant == machine {
            self.place_workspace(workspace_id, machine, c.generation)
                .await?;
            if let Some(r) = self.remote(machine) {
                r.announce(true, false);
            }
        } else {
            self.seats.decide(workspace_id, &c.claimant);
            self.save_placement().await;
        }
        Ok(())
    }

    pub(super) async fn manager_save_status(&self, workspace_id: &str) -> Result<SaveStatus> {
        if let Some(s) = self.saves_at(workspace_id)? {
            return s.manager.save_status(workspace_id).await;
        }
        Ok(self.saver.status(self, workspace_id))
    }

    pub(super) async fn manager_saves_overview(&self) -> Result<SavesOverview> {
        if let Some(s) = self.at_manager()? {
            return s.manager.saves_overview().await;
        }
        let saver = Arc::clone(&self.saver);
        let overview = self.handle.spawn(async move { saver.overview().await });
        overview.await.map_err(Error::from_display)?
    }

    pub(super) async fn manager_set_saving(&self, machine: &str, on: bool) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.set_saving(machine, on).await;
        }
        let own = machine.is_empty();
        let place = match own {
            true => self.own_key().unwrap_or_default(),
            false => machine.to_owned(),
        };
        let saver = Arc::clone(&self.saver);
        let set = self
            .handle
            .spawn(async move { saver.set(&place, own, on).await });
        set.await.map_err(Error::from_display)
    }

    pub(super) async fn manager_delete_saves(&self, workspace_id: &str) -> Result<()> {
        if let Some(s) = self.saves_at(workspace_id)? {
            return s.manager.delete_saves(workspace_id).await;
        }
        if self.is_moving(workspace_id) {
            return Err(Error::new("The workspace is being moved."));
        }
        let (saver, id) = (Arc::clone(&self.saver), workspace_id.to_owned());
        let deleted = self.handle.spawn(async move {
            saver.delete(&id).await;
        });
        deleted.await.map_err(Error::from_display)
    }

    pub(super) async fn manager_ensure_project(
        &self,
        machine: &str,
        project_id: &str,
    ) -> Result<String> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (machine, project) = (machine.to_owned(), project_id.to_owned());
        let ensured = self
            .handle
            .spawn(async move { me.ensure_project(&machine, &project).await });
        ensured.await.map_err(Error::from_display)?
    }

    pub(super) async fn manager_move_workspace(
        &self,
        workspace_id: &str,
        machine: &str,
        stop: bool,
    ) -> Result<String> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        if let Some((provider, profile)) = sandbox_of(machine) {
            return self
                .manager_start_sandbox(&SandboxStart {
                    provider: provider.to_owned(),
                    profile: profile.to_owned(),
                    workspace_id: workspace_id.to_owned(),
                    stop,
                    ..SandboxStart::default()
                })
                .await;
        }
        let (id, machine) = (workspace_id.to_owned(), machine.to_owned());
        self.handle
            .spawn(me.start_move(id, machine, stop))
            .await
            .map_err(Error::from_display)?
    }

    pub(super) async fn manager_cancel_move(&self, workspace_id: &str) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = workspace_id.to_owned();
        self.handle
            .spawn(async move { me.cancel_move(&id).await })
            .await
            .map_err(Error::from_display)?
    }

    pub(super) async fn manager_recover_workspace(
        &self,
        workspace_id: &str,
        machine: &str,
    ) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (id, machine) = (workspace_id.to_owned(), machine.to_owned());
        self.handle
            .spawn(me.recover(id, machine))
            .await
            .map_err(Error::from_display)?
    }

    pub(super) async fn manager_copy_missing_files(&self, workspace_id: &str) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = workspace_id.to_owned();
        self.handle
            .spawn(async move { me.copy_missing(&id).await })
            .await
            .map_err(Error::from_display)?
    }

    pub(super) async fn manager_list_moves(&self) -> Result<Vec<WorkspaceMove>> {
        Ok(self.shown_moves())
    }

    pub(super) async fn manager_list_project_setups(&self) -> Result<Vec<ProjectSetup>> {
        Ok(self.project_setups())
    }

    pub(super) async fn manager_cancel_project_setup(
        &self,
        machine: &str,
        project_id: &str,
    ) -> Result<()> {
        self.cancel_setup(machine, project_id);
        Ok(())
    }
}
