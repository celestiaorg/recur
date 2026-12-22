//! Setting a project up on a machine that does not have it: from its remote when that machine can
//! read it, else by a bundle from a machine that has it (`docs/places.md`, Views).

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use recur_domain::{Project, SavePart};
use recur_services::api::ProjectSetup;
use recur_services::events::MachinesChanged;
use recur_services::{AppEvent, Error, Result, Services};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::Router;
use super::rows::Lists;
use crate::devices::random_hex;

/// Of one piece.
const ATTEMPTS: u32 = 5;
const RETRY: std::time::Duration = std::time::Duration::from_secs(3);

type Outcome = Option<std::result::Result<String, String>>;

struct Setup {
    step: String,
    cancel: CancellationToken,
    outcome: watch::Sender<Outcome>,
}

/// By machine (empty is this one) and project, as shown.
#[derive(Default)]
pub(super) struct Setups(Mutex<BTreeMap<(String, String), Setup>>);

impl Router {
    /// Has `machine` (empty for this one) get a project, and returns what it is called here then.
    /// A call while that goes on waits for it.
    pub async fn ensure_project(&self, machine: &str, project: &str) -> Result<String> {
        self.ensure_project_from(machine, project, None).await
    }

    /// As `ensure_project`, with the code from `from` (empty for this one) when it is named.
    pub(super) async fn ensure_project_from(
        &self,
        machine: &str,
        project: &str,
        from: Option<&str>,
    ) -> Result<String> {
        // Right after a start this machine's own are not known yet, and they come first.
        if self.joined.lock().projects.is_none() {
            self.read_projects("").await?;
        }
        let is = |place: &Option<String>| place.as_deref().unwrap_or_default() == machine;
        if self.project_places(project).iter().any(|(p, _)| is(p)) {
            return Ok(project.to_owned());
        }
        let key = (machine.to_owned(), project.to_owned());
        let mut outcome = {
            let mut setups = self.setups.0.lock();
            let running = setups
                .get(&key)
                .filter(|s| s.outcome.borrow().is_none())
                .map(|s| s.outcome.subscribe());
            match running {
                Some(o) => o,
                None => {
                    let cancel = CancellationToken::new();
                    let (tx, rx) = watch::channel(None);
                    let setup = Setup {
                        step: "Looking for it".into(),
                        cancel: cancel.clone(),
                        outcome: tx,
                    };
                    setups.insert(key.clone(), setup);
                    let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
                    let from = from.map(str::to_owned);
                    self.handle.spawn(me.set_project_up(key, from, cancel));
                    rx
                }
            }
        };
        let done = outcome.wait_for(Option::is_some).await;
        match done.ok().and_then(|o| o.clone()) {
            Some(Ok(id)) => Ok(id),
            Some(Err(e)) => Err(Error::new(e)),
            None => Err(Error::new("closing")),
        }
    }

    async fn set_project_up(
        self: Arc<Self>,
        key: (String, String),
        from: Option<String>,
        cancel: CancellationToken,
    ) {
        let token = random_hex(8);
        let installed = tokio::select! {
            r = self.install(&key, from.as_deref(), &token) => r,
            () = cancel.cancelled() => {
                if let Ok(s) = self.at_place(&key.0) {
                    let _ = s.projects.cancel_project_install(&token).await;
                }
                Err(Error::new("it was cancelled"))
            }
        };
        if let Some(s) = self.setups.0.lock().get_mut(&key) {
            if let Err(e) = &installed {
                tracing::info!("set up {} at {:?}: {}", key.1, key.0, e.message);
            }
            s.outcome
                .send_replace(Some(installed.map_err(|e| e.message)));
        }
        self.setup_changed(&key.0);
    }

    fn at_place(&self, key: &str) -> Result<Services> {
        match key {
            "" => Ok(self.local.clone()),
            key => self.on_machine(key),
        }
    }

    fn step(&self, key: &(String, String), step: String) {
        if let Some(s) = self.setups.0.lock().get_mut(key) {
            s.step = step;
        }
        self.setup_changed(&key.0);
    }

    fn setup_changed(&self, machine: &str) {
        self.publish(AppEvent::MachinesChanged(MachinesChanged {
            machine: machine.to_owned(),
            ..Default::default()
        }));
    }

    /// The places that have the project and answer, with its id there as each one's services
    /// take it.
    fn sources(&self, project: &str) -> Vec<(String, Services)> {
        let places = self.project_places(project).into_iter();
        places
            .filter_map(|(place, _)| {
                let key = place.unwrap_or_default();
                // What an untrusted box says the code is goes nowhere.
                if self.remote(&key).is_some_and(|r| r.is_sandbox()) {
                    return None;
                }
                let up = key.is_empty() || self.remote(&key).is_some_and(|r| r.connected());
                let services = self.at_place(&key).ok().filter(|_| up)?;
                Some((key, services))
            })
            .collect()
    }

    async fn install(
        &self,
        key: &(String, String),
        only: Option<&str>,
        token: &str,
    ) -> Result<String> {
        let (machine, project) = key;
        let there = self.at_place(machine)?;
        // One source, and no other in its place when that fails: which machine's code a person
        // gets is not for whoever answers to say. This machine's own comes first.
        let all = self.project_places(project);
        let all = all.iter().filter(|(p, _)| {
            let r = p.as_deref().and_then(|k| self.remote(k));
            r.is_none_or(|r| !r.is_sandbox())
        });
        let all = all.count();
        let sources = self.sources(project);
        let source = sources
            .iter()
            .filter(|(place, _)| only.is_none_or(|f| place == f))
            .min_by_key(|(place, _)| !place.is_empty());
        let (place, from) =
            source.ok_or_else(|| Error::new("no machine that has this project can be reached"))?;
        let mut install = from.projects.export_project(project).await?;
        install.token = token.to_owned();
        if install.remote.is_empty() && install.link.is_empty() {
            // Nothing else says that they are one.
            install.link = format!("link:{}", random_hex(16));
            self.link(from, project, &install.link).await?;
            self.read_projects(place).await?;
        }
        let mut cloning = String::new();
        if !install.remote.is_empty() {
            let host = recur_git::join_key(&install.remote).unwrap_or_default();
            self.step(key, format!("Cloning {host}"));
            match there.projects.install_project(&install).await {
                Ok(p) => return self.installed(machine, p).await,
                Err(e) => cloning = format!("{host} cannot be cloned there: {}", e.message),
            }
        }
        if !place.is_empty() && all > 1 && only.is_none() {
            let why = "Several machines have this project, and none of them is this one. Set it up there by hand, or give that machine access to its remote.";
            return Err(Error::new([cloning.as_str(), why].join("\n").trim()));
        }
        let name = match place.as_str() {
            "" => "this machine".to_owned(),
            p => self
                .remote(p)
                .map_or_else(String::new, |r| r.saved.lock().name.clone()),
        };
        self.step(key, format!("Reading it from {name}"));
        let carried = self.carry(key, from, &there, &name).await;
        let part =
            carried.map_err(|e| Error::new([cloning.as_str(), &e.message].join("\n").trim()))?;
        install.bundle = Some(part);
        self.step(key, "Setting it up".into());
        let p = there.projects.install_project(&install).await?;
        self.installed(machine, p).await
    }

    pub(super) async fn link(&self, from: &Services, project: &str, link: &str) -> Result<()> {
        let p = from.projects.get_project(project).await?;
        let linked = Project {
            link: link.to_owned(),
            ..p
        };
        from.projects.update_project_run_config(&linked).await?;
        Ok(())
    }

    /// Takes a project's bundle from one machine to another.
    async fn carry(
        &self,
        key: &(String, String),
        from: &Services,
        to: &Services,
        name: &str,
    ) -> Result<SavePart> {
        let part = from.projects.bundle_project(&key.1).await?;
        self.carry_part(from, to, &part, &|percent| {
            self.step(key, format!("Sending it from {name}, {percent}%"));
        })
        .await?;
        Ok(part)
    }

    /// Takes a file from one machine to another. A lost piece is asked for again.
    pub(super) async fn carry_part(
        &self,
        from: &Services,
        to: &Services,
        part: &SavePart,
        told: &(dyn Fn(i64) + Sync),
    ) -> Result<()> {
        let mut here = 0;
        let mut failures = 0;
        let mut said = -1;
        while here < part.size {
            let piece = async {
                let data = from
                    .projects
                    .read_project_bundle(&part.sha256, here)
                    .await?;
                if data.is_empty() {
                    return Err(Error::new("the bundle is gone"));
                }
                to.projects.put_project_bundle(part, here, &data).await
            };
            match piece.await {
                Ok(n) => {
                    // The same answer again says that nothing arrived.
                    failures = if n == here { failures + 1 } else { 0 };
                    here = n;
                }
                Err(e) if failures + 1 < ATTEMPTS => {
                    tracing::debug!("bundle: {}", e.message);
                    failures += 1;
                    tokio::time::sleep(RETRY).await;
                }
                Err(e) => return Err(e),
            }
            if failures >= ATTEMPTS {
                return Err(Error::new("code transfer failed"));
            }
            let percent = here * 100 / part.size;
            if percent != said {
                said = percent;
                told(percent);
            }
        }
        Ok(())
    }

    /// What is made next is the project's that the lists say.
    pub(super) async fn installed(&self, machine: &str, p: Project) -> Result<String> {
        let Some(r) = self.remote(machine) else {
            self.read_projects(machine).await?;
            return Ok(p.id);
        };
        let own = r.place.own_project(&p.id).map_err(Error::from)?;
        self.read_projects(machine).await?;
        // Another read may have brought the row in first and not named it yet.
        self.rejoin();
        Ok(r.place.project(&own))
    }

    async fn read_projects(&self, machine: &str) -> Result<()> {
        let Some(r) = self.remote(machine) else {
            let list = self.local.projects.list_projects().await?;
            self.know_projects(&list).await;
            return Ok(());
        };
        r.fetch(&r.services()?, Lists::PROJECTS).await;
        r.announce(true, false);
        Ok(())
    }

    pub(super) fn project_setups(&self) -> Vec<ProjectSetup> {
        let setups = self.setups.0.lock();
        let all = setups.iter().map(|((machine, project), s)| {
            let outcome = s.outcome.borrow().clone();
            ProjectSetup {
                machine: machine.clone(),
                project_id: project.clone(),
                step: s.step.clone(),
                done: matches!(outcome, Some(Ok(_))),
                error: match outcome {
                    Some(Err(e)) => e,
                    _ => String::new(),
                },
            }
        });
        all.collect()
    }

    pub(super) fn cancel_setup(&self, machine: &str, project: &str) {
        let key = (machine.to_owned(), project.to_owned());
        let mut setups = self.setups.0.lock();
        match setups.get(&key) {
            Some(s) if s.outcome.borrow().is_none() => s.cancel.cancel(),
            // What is over is put away.
            _ => {
                setups.remove(&key);
            }
        }
    }
}
