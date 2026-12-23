//! Other machines whose rows are in the fake's own seed, under their ids.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use recur_domain::{bare_id, is_permanent, machine_of, on_machine};

use super::Seed;
use crate::api::{Sandboxes, WorkspaceMove};
use crate::machines::{
    Forward, HostStatus, Known, Machine, MachineState, MachinesService, Manager, MovePlace,
    PairingCode, ThisMachine, WorkspaceCopy,
};
use crate::{Error, Result, Services};

type Places = Vec<(Option<String>, String)>;

#[derive(Default)]
pub struct FakeMachines {
    list: Mutex<Vec<Machine>>,
    services: Mutex<BTreeMap<String, Services>>,
    known: Mutex<BTreeMap<String, Arc<Known>>>,
    /// Permanent workspaces of machines.
    placed: Mutex<BTreeMap<String, String>>,
    /// Machines that have a project of this id here, and its id there.
    joined: Mutex<BTreeMap<String, Places>>,
    /// While set, a call that names a machine out of reach fails, and is noted here.
    pub cut_off: Mutex<Option<Vec<&'static str>>>,
    /// What the next `add` fails with.
    pub add_error: Mutex<Option<String>>,
    /// The machines asked to retry.
    pub retried: Mutex<Vec<String>>,
    /// The machines asked for their models again.
    pub known_refreshed: Mutex<Vec<String>>,
    pub manager: Mutex<Option<Manager>>,
    pub moves: Mutex<Vec<WorkspaceMove>>,
    pub sandboxes: Mutex<Sandboxes>,
    pub copies: Mutex<Vec<WorkspaceCopy>>,
    /// Why a machine takes no workspace, by key.
    pub why_not: Mutex<BTreeMap<String, String>>,
    /// The copies that were ended: machine, and whether it was kept.
    pub ended: Mutex<Vec<(String, bool)>>,
    pub forwards: Mutex<Vec<Forward>>,
    /// The local port the next `forward` gets instead of the same one, or what it fails with.
    pub forward_as: Mutex<Option<std::result::Result<u16, String>>>,
}

impl FakeMachines {
    pub(super) fn add(&self, name: &str, state: MachineState) -> String {
        let mut list = self.list.lock();
        let key = format!("m{:012x}", 0xa0 + list.len());
        list.push(Machine {
            key: key.clone(),
            name: name.to_owned(),
            target: format!("ssh://{name}"),
            ssh: name.to_owned(),
            state,
            manager: false,
            via: String::new(),
            dialed: false,
            sandbox: false,
            app: String::new(),
        });
        key
    }

    pub(super) fn set_state(&self, key: &str, state: MachineState) {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.state = state;
        }
    }

    /// The services that answer for `key`; those of the last [`super::Fake::services`] without
    /// one ("").
    pub fn set_services(&self, key: &str, services: Services) {
        self.services.lock().insert(key.to_owned(), services);
    }

    pub fn set_known(&self, key: &str, known: Known) {
        self.known.lock().insert(key.to_owned(), Arc::new(known));
    }

    /// Has the machine be the Manager.
    pub fn set_manager_of(&self, key: &str, offer: bool) {
        for m in self.list.lock().iter_mut() {
            m.manager = m.key == key;
        }
        *self.manager.lock() = Some(Manager {
            key: key.to_owned(),
            offer,
            offered: MachineState::Connected,
        });
    }

    pub fn set_offered(&self, state: MachineState) {
        if let Some(m) = &mut *self.manager.lock() {
            m.offered = state;
        }
    }

    /// Has the machine have a project of this client's.
    pub fn set_up(&self, key: &str, project: &str) {
        let place = (Some(key.to_owned()), project.to_owned());
        let mut joined = self.joined.lock();
        joined.entry(project.to_owned()).or_default().push(place);
    }

    /// Has the machine reached through `manager`.
    pub fn set_via(&self, key: &str, manager: &str, dialed: bool) {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.via = manager.to_owned();
            m.dialed = dialed;
        }
    }

    /// Has the machine have a workspace of this client's.
    pub fn put(&self, key: &str, workspace: &str) {
        let mut placed = self.placed.lock();
        placed.insert(workspace.to_owned(), key.to_owned());
    }

    pub fn set_sandbox(&self, key: &str) {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.sandbox = true;
        }
    }

    pub fn set_app(&self, key: &str, app: &str) {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.app = app.to_owned();
        }
    }

    pub fn set_target(&self, key: &str, target: &str) {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.target = target.to_owned();
            m.ssh = target.strip_prefix("ssh://").unwrap_or_default().to_owned();
        }
    }
}

#[async_trait]
impl MachinesService for FakeMachines {
    fn list(&self) -> Vec<Machine> {
        self.list.lock().clone()
    }

    fn services(&self, key: &str) -> Option<Services> {
        let all = self.services.lock();
        all.get(key).or_else(|| all.get("")).cloned()
    }

    fn place(&self, id: &str) -> Option<String> {
        let own = machine_of(id).map(str::to_owned);
        own.or_else(|| self.placed.lock().get(id).cloned())
    }

    fn project_places(&self, id: &str) -> Vec<(Option<String>, String)> {
        let own = (machine_of(id).map(str::to_owned), bare_id(id).to_owned());
        let joined = self.joined.lock().get(id).cloned();
        std::iter::once(own)
            .chain(joined.into_iter().flatten())
            .collect()
    }

    fn moves(&self) -> Vec<WorkspaceMove> {
        self.moves.lock().clone()
    }

    fn sandboxes(&self) -> Sandboxes {
        self.sandboxes.lock().clone()
    }

    fn move_places(&self, workspace_id: &str, project_id: &str, _: bool) -> Vec<MovePlace> {
        let at = self.place(workspace_id);
        let has = self.project_places(project_id);
        let machines = self.list();
        let all = std::iter::once((None, "This machine".to_owned(), true));
        let all = all.chain(machines.iter().map(|m| {
            let up = m.connected();
            (Some(m.key.clone()), m.name.clone(), up)
        }));
        let why = self.why_not.lock();
        all.filter(|(key, ..)| *key != at)
            .map(|(key, name, up)| MovePlace {
                there: has.iter().any(|(k, _)| *k == key),
                name,
                why_not: match (up, key.as_ref().and_then(|k| why.get(k))) {
                    (false, _) => "Offline".into(),
                    (_, why) => why.cloned().unwrap_or_default(),
                },
                key: key.unwrap_or_default(),
            })
            .chain(self.sandboxes.lock().choices.iter().map(|c| MovePlace {
                key: c.place(),
                name: c.label(),
                there: true,
                why_not: c.why_not.clone(),
            }))
            .collect()
    }

    fn copies(&self, _: &str) -> Vec<WorkspaceCopy> {
        self.copies.lock().clone()
    }

    async fn end_copy(&self, _: &str, machine: &str, keep: bool) -> Result<String> {
        self.ended.lock().push((machine.to_owned(), keep));
        self.copies.lock().retain(|c| c.machine != machine);
        Ok(if keep { "kept".into() } else { String::new() })
    }

    async fn add(&self, target: &str, code: &str) -> Result<Machine> {
        if let Some(e) = self.add_error.lock().take() {
            return Err(Error::new(e));
        }
        // As the router reads a pasted link.
        let target = match code.trim().is_empty() || target.contains('#') {
            true => {
                recur_platform::pairing::parse_link(target)
                    .ok_or_else(|| Error::new(recur_platform::pairing::NOT_A_LINK))?
                    .0
            }
            false => target.to_owned(),
        };
        let key = self.add(&target, MachineState::Connected);
        let list = self.list.lock();
        let m = list.iter().find(|m| m.key == key).cloned();
        m.ok_or_else(|| Error::new("no such machine"))
    }

    fn manager(&self) -> Option<Manager> {
        self.manager.lock().clone()
    }

    async fn set_manager(&self, target: &str, code: &str, offer: bool) -> Result<Machine> {
        let mut m = MachinesService::add(self, target, code).await?;
        m.manager = true;
        self.list
            .lock()
            .iter_mut()
            .for_each(|x| x.manager = x.key == m.key);
        *self.manager.lock() = Some(Manager {
            key: m.key.clone(),
            offer,
            offered: MachineState::Connected,
        });
        Ok(m)
    }

    async fn use_as_manager(&self, key: &str, offer: bool) -> Result<Machine> {
        if let Some(e) = self.add_error.lock().take() {
            return Err(Error::new(e));
        }
        let m = self.list.lock().iter().find(|m| m.key == key).cloned();
        let m = m.ok_or_else(|| Error::new("no such machine"))?;
        self.set_manager_of(key, offer);
        Ok(Machine { manager: true, ..m })
    }

    async fn set_offer(&self, offer: bool) -> Result<()> {
        if let Some(m) = &mut *self.manager.lock() {
            m.offer = offer;
        }
        Ok(())
    }

    async fn leave_manager(&self) -> Result<()> {
        if let Some(m) = self.manager.lock().take() {
            self.list
                .lock()
                .retain(|x| x.key != m.key && x.via != m.key);
        }
        Ok(())
    }

    async fn rename(&self, key: &str, name: &str) -> Result<()> {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.name = name.to_owned();
        }
        Ok(())
    }

    async fn forget(&self, key: &str) -> Result<()> {
        self.list.lock().retain(|m| m.key != key);
        Ok(())
    }

    async fn set_ssh(&self, key: &str, ssh: &str) -> Result<()> {
        if let Some(m) = self.list.lock().iter_mut().find(|m| m.key == key) {
            m.ssh = ssh.to_owned();
        }
        Ok(())
    }

    fn retry(&self, key: &str) {
        self.retried.lock().push(key.to_owned());
    }

    fn known(&self, key: &str) -> Option<Arc<Known>> {
        self.known.lock().get(key).cloned()
    }

    fn refresh_known(&self, key: &str) {
        self.known_refreshed.lock().push(key.to_owned());
    }

    async fn upload(&self, _: &str, name: &str, _: Vec<u8>) -> Result<String> {
        Ok(format!("/uploads/{name}"))
    }

    fn set_app_focused(&self, _: bool) {}

    fn forwards(&self) -> Vec<Forward> {
        self.forwards.lock().clone()
    }

    async fn forward(&self, workspace_id: &str, port: u16) -> Result<Forward> {
        let local = match self.forward_as.lock().take() {
            Some(Err(e)) => return Err(Error::new(e)),
            Some(Ok(p)) => p,
            None if port == 0 => 4300,
            None => port,
        };
        let mut all = self.forwards.lock();
        let is = |f: &&Forward| f.workspace_id == workspace_id && f.port == port;
        if let Some(f) = all.iter().find(is) {
            return Ok(f.clone());
        }
        let f = Forward {
            workspace_id: workspace_id.to_owned(),
            port,
            local,
            ..Forward::default()
        };
        all.push(f.clone());
        Ok(f)
    }

    fn stop_forward(&self, workspace_id: &str, port: u16) {
        self.forwards
            .lock()
            .retain(|f| f.workspace_id != workspace_id || f.port != port);
    }
}

/// Remote control of the fake's own machine.
#[derive(Default)]
pub struct FakeHost {
    pub status: Mutex<HostStatus>,
    pub pair_error: Mutex<Option<String>>,
}

#[async_trait]
impl ThisMachine for FakeHost {
    async fn status(&self) -> Result<HostStatus> {
        Ok(HostStatus {
            app: "0.7.2".into(),
            ..self.status.lock().clone()
        })
    }

    async fn pair(&self, kind: &str, url: Option<&str>) -> Result<PairingCode> {
        if let Some(e) = self.pair_error.lock().take() {
            return Err(Error::new(e));
        }
        let node = self.status.lock().node.clone();
        let link = match (url, node) {
            (Some(u), _) => Some(format!("{u}/#pair=ABCD-EFGH")),
            (None, Some(n)) => Some(format!("https://recur.build/pair/#pair=ABCD-EFGH&host={n}")),
            (None, _) => None,
        };
        Ok(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            qr: match &link {
                Some(_) if kind == "phone" => vec![vec![true, false], vec![false, true]],
                _ => Vec::new(),
            },
            link,
            expires_at: chrono::Utc::now().timestamp_millis() + 600_000,
        })
    }

    async fn revoke(&self, device: &str) -> Result<()> {
        self.status.lock().devices.retain(|d| d.id != device);
        Ok(())
    }
}

impl Seed {
    /// Adds these rows to `into` as `key`'s. A project with a join key that is already there is
    /// that one.
    pub(super) fn join(self, key: &str, into: &mut Seed, machines: &FakeMachines) {
        let on = |id: &mut String| *id = on_machine(key, id);
        let workspace = |id: &mut String| {
            if is_permanent(id) {
                machines.placed.lock().insert(id.clone(), key.to_owned());
            } else {
                on(id);
            }
        };
        let mut shown = BTreeMap::new();
        for mut p in self.projects {
            let own = p.id.clone();
            let same = into.projects.iter().find(|x| x.join_key == p.join_key);
            if let Some(rep) = same.filter(|_| !p.join_key.is_empty()) {
                let place = (Some(key.to_owned()), own.clone());
                let mut joined = machines.joined.lock();
                joined.entry(rep.id.clone()).or_default().push(place);
                shown.insert(own, rep.id.clone());
                continue;
            }
            on(&mut p.id);
            on(&mut p.group_id);
            shown.insert(own, p.id.clone());
            into.projects.push(p);
        }
        let project = |id: &mut String| match shown.get(id) {
            Some(shown) => id.clone_from(shown),
            None => on(id),
        };
        for mut w in self.workspaces {
            workspace(&mut w.id);
            workspace(&mut w.parent_id);
            project(&mut w.project_id);
            on(&mut w.host_pr_id);
            into.workspaces.push(w);
        }
        for mut p in self.prs {
            on(&mut p.id);
            workspace(&mut p.workspace_id);
            project(&mut p.project_id);
            into.prs.push(p);
        }
        for mut i in self.inbox {
            on(&mut i.id);
            workspace(&mut i.workspace_id);
            if let Some((kind, rest)) = i.target.split_once(':').filter(|(k, _)| *k != "view") {
                let (id, after) = rest.split_at(rest.find(':').unwrap_or(rest.len()));
                let mut id = id.to_owned();
                workspace(&mut id);
                i.target = format!("{kind}:{id}{after}");
            }
            into.inbox.push(i);
        }
    }
}
