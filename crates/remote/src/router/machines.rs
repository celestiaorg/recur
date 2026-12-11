//! The saved machines: `machines.json` in the client's data dir, tokens in the secret vault.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use recur_services::api::WorkspaceMove;
use recur_services::events::MachinesChanged;
use recur_services::machines::{
    Forward, IdKind, Known, Machine, MachineState, MachinesService, Manager, MovePlace,
    WorkspaceCopy,
};
use recur_services::{AppEvent, Error, Result, Services};

use super::managing::machine_name;
use super::remote::{Reach, Remote, Saved};
use super::rows::{Lists, write_json};
use super::{Router, WINDOW};
use crate::client::{Target, pair};
use crate::protocol::PairRequest;

/// Device tokens by machine id. Calls block.
pub trait Tokens: Send + Sync {
    fn load(&self) -> std::io::Result<BTreeMap<String, String>>;
    fn set(&self, machine: &str, token: Option<&str>) -> std::io::Result<()>;
}

impl Tokens for recur_store::TokenVault {
    fn load(&self) -> std::io::Result<BTreeMap<String, String>> {
        Self::load(self)
    }

    fn set(&self, machine: &str, token: Option<&str>) -> std::io::Result<()> {
        Self::set(self, machine, token)
    }
}

/// A pasted pairing link as its address and code; else the address and code given.
fn unpack(target: &str, code: &str) -> Result<(String, String)> {
    let (target, code) = (target.trim(), code.trim());
    if code.is_empty() || target.contains('#') {
        return recur_platform::pairing::parse_link(target)
            .ok_or_else(|| Error::new(recur_platform::pairing::NOT_A_LINK));
    }
    Ok((target.to_owned(), code.to_owned()))
}

impl Router {
    fn file(&self) -> PathBuf {
        self.opts.data_dir.join("machines.json")
    }

    pub(super) fn rows_path(&self, key: &str) -> PathBuf {
        self.opts
            .data_dir
            .join("machines")
            .join(format!("{key}.json"))
    }

    /// Shows the saved machines with their last rows, then reads their tokens and connects.
    pub(super) fn load_machines(self: &Arc<Self>) {
        let saved: Vec<Saved> = match std::fs::read(self.file()) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::error!("{}: {e}", self.file().display());
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        let remotes: Vec<Arc<Remote>> = saved
            .into_iter()
            .filter_map(|s| {
                Some(Remote::new(
                    self,
                    recur_domain::machine_key(&s.id)?,
                    s,
                    None,
                ))
            })
            .collect();
        if remotes.is_empty() {
            return;
        }
        self.machines.write().clone_from(&remotes);
        for r in &remotes {
            // What sleeps is asked before anything is dialed.
            if r.is_sandbox() && r.managed_here() {
                r.connect(&self.handle, String::new());
            }
        }
        self.load_managed();
        let (router, handle) = (Arc::clone(self), self.handle.clone());
        self.handle.spawn(async move {
            let vault = Arc::clone(&router.opts.tokens);
            let tokens = tokio::task::spawn_blocking(move || vault.load()).await;
            let tokens = match tokens {
                Ok(Ok(t)) => Ok(t),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            for r in remotes.into_iter().filter(|r| !r.is_sandbox()) {
                let (id, dialed) = {
                    let s = r.saved.lock();
                    (s.id.clone(), s.dialed)
                };
                if dialed {
                    r.connect(&handle, String::new());
                    continue;
                }
                match &tokens {
                    Ok(t) => match t.get(&id) {
                        Some(token) => r.connect(&handle, token.clone()),
                        None => r.set_state(MachineState::Refused(
                            "Its token is missing. Remove it and pair again.".into(),
                        )),
                    },
                    Err(e) => r.set_state(MachineState::Refused(format!("Tokens: {e}"))),
                }
            }
        });
    }

    /// Writes the list as it is when its turn comes.
    pub(super) async fn save_machines(&self) -> Result<()> {
        let _turn = self.saving.lock().await;
        let saved: Vec<Saved> = self
            .remotes()
            .iter()
            .filter(|r| !matches!(r.reach, Reach::Via(_)))
            .map(|r| r.saved.lock().clone())
            .collect();
        let path = self.file();
        tokio::task::spawn_blocking(move || write_json(&path, &saved))
            .await
            .map_err(Error::from_display)?
            .map_err(Error::from_display)
    }

    async fn set_token(&self, machine: &str, token: Option<String>) -> Result<()> {
        let (vault, machine) = (Arc::clone(&self.opts.tokens), machine.to_owned());
        tokio::task::spawn_blocking(move || vault.set(&machine, token.as_deref()))
            .await
            .map_err(Error::from_display)?
            .map_err(Error::from_display)
    }

    /// The Manager's services, for a machine that is only here through it.
    fn over(&self, r: &Remote) -> Result<Option<Services>> {
        match &r.reach {
            Reach::Via(key) => self.on_machine(key).map(Some),
            _ => Ok(None),
        }
    }

    pub(super) async fn forget_machine(self: Arc<Self>, r: Arc<Remote>) -> Result<()> {
        let (id, key) = (r.saved.lock().id.clone(), r.key.clone());
        self.machines.write().retain(|m| m.key != key);
        r.close();
        self.seats.forget(&key);
        self.rejoin();
        r.announce(true, false);
        let _ = tokio::fs::remove_file(self.rows_path(&key)).await;
        self.save_machines().await?;
        self.save_placement().await;
        self.set_token(&id, None).await?;
        // It may be one of the Manager's.
        if let Some(m) = self.manager_remote()
            && let Ok(c) = m.client()
        {
            let said = c.managed().borrow().clone();
            if let Some(said) = said {
                self.manager_says(&m, &said).await;
            }
        }
        Ok(())
    }

    async fn end_copy_at(&self, id: &str, key: &str, keep: bool) -> Result<String> {
        let copy = self.seats.copies(id).into_iter().find(|c| c.machine == key);
        let copy = copy.ok_or_else(|| Error::new("That machine has no copy of it."))?;
        let services = match key {
            "" => self.local.clone(),
            key => self.on_machine(key)?,
        };
        let saves = &services.saves;
        let kept = saves.discard_copy(id, copy.generation, keep, true).await?;
        match self.remote(key) {
            Some(r) => {
                r.fetch(&services, Lists::WORKSPACES).await;
                r.announce(true, false);
            }
            None => {
                self.local_workspaces().await?;
                self.publish(AppEvent::MachinesChanged(MachinesChanged {
                    rows: true,
                    ..Default::default()
                }));
            }
        }
        Ok(kept.map(|w| w.id).unwrap_or_default())
    }

    fn saved(&self, key: &str) -> Result<Arc<Remote>> {
        self.remote(key)
            .ok_or_else(|| Error::new("no such machine"))
    }

    /// With `manager` it is this client's Manager, and that says whether it may run things here.
    pub(super) async fn add_machine(
        self: Arc<Self>,
        target: String,
        code: String,
        manager: Option<bool>,
    ) -> Result<Machine> {
        let req = PairRequest {
            code,
            name: self.opts.device_name.clone(),
            kind: "desktop".into(),
        };
        let at = Target::parse(&target)?;
        let paired = pair(&at, &req).await?;
        let saved = Saved {
            id: paired.machine,
            name: paired.name,
            target,
            device: paired.device,
            manager: manager.is_some(),
            offer: manager == Some(true),
            ..Saved::default()
        };
        self.paired(saved, paired.token).await
    }

    /// Keeps a machine that gave this device `token`, and connects.
    pub(super) async fn paired(self: Arc<Self>, saved: Saved, token: String) -> Result<Machine> {
        if self.opts.machine_id.as_ref() == Some(&saved.id) {
            return Err(Error::new("That is this machine"));
        }
        let key = recur_domain::machine_key(&saved.id)
            .ok_or_else(|| Error::new("the host answered with a bad machine id"))?;
        // Nothing proves the id, so another address does not replace a saved machine.
        self.drop_via(&key);
        if let Some(r) = self.remote(&key) {
            let old = r.saved.lock().clone();
            let at = |s: &Saved| Target::parse(&s.target).ok();
            if old.id != saved.id || at(&old) != at(&saved) {
                return Err(Error::new(format!(
                    "This machine says it is {}, which is already here at {}. Forget that one first.",
                    old.name, old.target
                )));
            }
        }
        let saved = Saved {
            name: machine_name(&saved.name, &key),
            ..saved
        };
        self.set_token(&saved.id, Some(token.clone())).await?;
        // The same machine again, after this device was revoked.
        let remote = match self.remote(&key) {
            Some(r) => {
                let mut old = r.saved.lock();
                let (name, ssh) = (old.name.clone(), old.ssh.clone());
                let manager = old.manager || saved.manager;
                let offer = if saved.manager {
                    saved.offer
                } else {
                    old.offer
                };
                *old = Saved {
                    name,
                    ssh,
                    manager,
                    offer,
                    ..saved
                };
                drop(old);
                r
            }
            None => {
                let r = Remote::new(&self, key, saved, None);
                self.machines.write().push(Arc::clone(&r));
                r
            }
        };
        remote.set_state(MachineState::Connecting);
        remote.connect(&self.handle, token);
        remote.announce(true, false);
        self.save_machines().await?;
        Ok(remote.machine())
    }
}

#[async_trait]
impl MachinesService for Router {
    fn list(&self) -> Vec<Machine> {
        self.remotes().iter().map(|r| r.machine()).collect()
    }

    fn services(&self, key: &str) -> Option<Services> {
        self.on_machine(key).ok()
    }

    fn place(&self, id: &str) -> Option<String> {
        self.place_of(id)
    }

    fn shown(&self, key: &str, kind: IdKind, id: &str) -> String {
        match (self.remote(key), kind) {
            (Some(r), IdKind::Workspace) => r.place.workspace(id),
            (Some(r), IdKind::Project) => r.place.project(id),
            (Some(r), IdKind::Pr) => r.place.pr(id),
            (Some(r), IdKind::Other) => r.place.id(id),
            (None, _) => recur_domain::on_machine(key, id),
        }
    }

    fn project_places(&self, id: &str) -> Vec<(Option<String>, String)> {
        Router::project_places(self, id)
    }

    fn moves(&self) -> Vec<WorkspaceMove> {
        self.shown_moves()
    }

    fn sandboxes(&self) -> recur_services::api::Sandboxes {
        self.boxes.view()
    }

    fn move_places(&self, workspace_id: &str, project_id: &str, recover: bool) -> Vec<MovePlace> {
        match recover {
            true => self.places_to_recover(workspace_id, project_id),
            false => self.places_to_move(workspace_id, project_id),
        }
    }

    fn copies(&self, workspace_id: &str) -> Vec<WorkspaceCopy> {
        self.seats.copies(workspace_id)
    }

    async fn end_copy(&self, workspace_id: &str, machine: &str, keep: bool) -> Result<String> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (id, key) = (workspace_id.to_owned(), machine.to_owned());
        self.handle
            .spawn(async move { me.end_copy_at(&id, &key, keep).await })
            .await
            .map_err(Error::from_display)?
    }

    async fn add(&self, target: &str, code: &str) -> Result<Machine> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (target, code) = unpack(target, code)?;
        // Views poll this off the runtime.
        self.handle
            .spawn(async move {
                if me.manager_remote().is_none() {
                    return me.add_machine(target, code, None).await;
                }
                let key = me.manager_add_machine(&target, &code).await?;
                // The Manager says what it has in a frame of its own.
                for _ in 0..100 {
                    if let Some(r) = me.remote(&key) {
                        return Ok(r.machine());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(Error::new("the Manager has it, but has not said so yet"))
            })
            .await
            .map_err(Error::from_display)?
    }

    fn manager(&self) -> Option<Manager> {
        self.the_manager()
    }

    async fn set_manager(&self, target: &str, code: &str, offer: bool) -> Result<Machine> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (target, code) = unpack(target, code)?;
        self.handle
            .spawn(me.use_manager(target, code, offer))
            .await
            .map_err(Error::from_display)?
    }

    async fn use_as_manager(&self, key: &str, offer: bool) -> Result<Machine> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(me.use_paired(key.to_owned(), offer))
            .await
            .map_err(Error::from_display)?
    }

    async fn set_offer(&self, offer: bool) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(async move { me.offer_this(offer).await })
            .await
            .map_err(Error::from_display)?
    }

    async fn leave_manager(&self) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(me.leave())
            .await
            .map_err(Error::from_display)?
    }

    async fn rename(&self, key: &str, name: &str) -> Result<()> {
        let r = self.saved(key)?;
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::new("a machine needs a name"));
        }
        if let Some(s) = self.over(&r)? {
            let (key, name) = (key.to_owned(), name.to_owned());
            return self
                .handle
                .spawn(async move { s.manager.rename_machine(&key, &name).await })
                .await
                .map_err(Error::from_display)?;
        }
        r.saved.lock().name = name.to_owned();
        r.announce(false, false);
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(async move { me.save_machines().await })
            .await
            .map_err(Error::from_display)?
    }

    async fn set_ssh(&self, key: &str, ssh: &str) -> Result<()> {
        let r = self.saved(key)?;
        let ssh = ssh.trim();
        if ssh.starts_with('-') || ssh.contains(char::is_whitespace) {
            return Err(Error::new(format!("{ssh:?} is not an ssh name")));
        }
        r.saved.lock().ssh = ssh.to_owned();
        r.announce(false, false);
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(async move { me.save_machines().await })
            .await
            .map_err(Error::from_display)?
    }

    async fn forget(&self, key: &str) -> Result<()> {
        let r = self.saved(key)?;
        if r.is_sandbox() {
            return Err(Error::new("That is a sandbox: delete it instead."));
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        if let Some(s) = self.over(&r)? {
            let key = key.to_owned();
            return self
                .handle
                .spawn(async move { s.manager.forget_machine(&key).await })
                .await
                .map_err(Error::from_display)?;
        }
        if r.saved.lock().manager {
            return self.leave_manager().await;
        }
        self.handle
            .spawn(me.forget_machine(r))
            .await
            .map_err(Error::from_display)?
    }

    fn retry(&self, key: &str) {
        let Some(r) = self.remote(key) else { return };
        if let Ok(c) = r.client() {
            c.retry_now();
        }
        if let Ok(Some(s)) = self.over(&r) {
            let key = key.to_owned();
            self.handle.spawn(async move {
                let _ = s.manager.retry_machine(&key).await;
            });
        }
    }

    fn known(&self, key: &str) -> Option<Arc<Known>> {
        self.remote(key)?.rows.lock().known.clone()
    }

    fn refresh_known(&self, key: &str) {
        if let Some(r) = self.remote(key) {
            r.revalidate(Lists::KNOWN);
        }
    }

    async fn upload(&self, key: &str, name: &str, bytes: Vec<u8>) -> Result<String> {
        let client = self.saved(key)?.client()?;
        client.upload(name, &bytes).await
    }

    fn set_app_focused(&self, focused: bool) {
        self.focus_app(WINDOW, focused);
    }

    fn forwards(&self) -> Vec<Forward> {
        self.list_forwards()
    }

    async fn forward(&self, workspace_id: &str, port: u16) -> Result<Forward> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(me.start_forward(workspace_id.to_owned(), port, false))
            .await
            .map_err(Error::from_display)?
    }

    async fn forward_by_itself(&self, workspace_id: &str, port: u16) -> Result<Forward> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.handle
            .spawn(me.start_forward(workspace_id.to_owned(), port, true))
            .await
            .map_err(Error::from_display)?
    }

    fn stop_forward(&self, workspace_id: &str, port: u16) {
        self.end_forward(workspace_id, port);
    }
}
