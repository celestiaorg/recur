//! `recur-host` put on other machines over this machine's ssh (`docs/places.md`, Runners over
//! ssh): what a person is shown before, the work itself, and the machine it ends as.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use recur_runners::ssh::{
    self, Action, Paired, Plan, Probe, ServiceKind, SshError, SshName, uninstall_changes,
};
use recur_runners::{Artifact, manifest_url};
use recur_services::api::{HostJob, HostPlan};
use recur_services::events::MachinesChanged;
use recur_services::{AppEvent, Error, Result, Services};
use tokio_util::sync::CancellationToken;

use super::Router;
use super::remote::{Reach, Remote, Saved};
use crate::protocol::{APP_VERSION, PROTOCOL};

/// Where a development build finds the hosts it installs: `<os>-<arch>/recur-host` and
/// `recur-cli`, of its own version.
const LOCAL: &str = "RECUR_HOST_ARTIFACTS";
/// How often a machine is asked whether its agents are done.
const DRAIN: Duration = Duration::from_secs(10);

/// Is told what happens, a line each.
pub type Progress<'a> = dyn Fn(&str) + Send + Sync + 'a;

/// What reaches machines over ssh; tests have their own.
#[async_trait]
pub trait Installer: Send + Sync {
    async fn probe(&self, ssh: &SshName) -> std::result::Result<Probe, SshError>;
    async fn artifact(&self, os: &str, arch: &str) -> std::result::Result<Artifact, String>;
    async fn apply(
        &self,
        ssh: &SshName,
        plan: &Plan,
        artifact: &Artifact,
        force: bool,
        progress: &Progress<'_>,
    ) -> std::result::Result<ServiceKind, SshError>;
    async fn pair(
        &self,
        ssh: &SshName,
        plan: &Plan,
        device: &str,
    ) -> std::result::Result<Paired, SshError>;
    async fn uninstall(
        &self,
        ssh: &SshName,
        erase: bool,
        force: bool,
    ) -> std::result::Result<(), SshError>;
}

/// The host of this very Recur for another machine.
pub(super) async fn host_artifact(
    cache: &Path,
    os: &str,
    arch: &str,
) -> std::result::Result<Artifact, String> {
    if !APP_VERSION.contains('+') {
        let url = manifest_url(APP_VERSION);
        return Artifact::release(&url, APP_VERSION, PROTOCOL, os, arch, cache).await;
    }
    let machine = format!("{os}-{arch}");
    let none = |why: &str| {
        format!(
            "This is a development build of Recur ({APP_VERSION}) and {why}. Set {LOCAL} to a folder that has {machine}/recur-host and {machine}/recur-cli of the same build."
        )
    };
    let dir = std::env::var_os(LOCAL).filter(|d| !d.is_empty());
    let dir = dir.ok_or_else(|| none("has no host to install"))?;
    let dir = Path::new(&dir).join(&machine);
    if !dir.join("recur-host").is_file() {
        return Err(none(&format!("{} has no recur-host", dir.display())));
    }
    tokio::task::spawn_blocking(move || Artifact::local(&dir, APP_VERSION, PROTOCOL))
        .await
        .map_err(|e| e.to_string())?
}

/// The system's ssh, and the hosts of this Recur's own version.
struct Ssh {
    cache: PathBuf,
}

#[async_trait]
impl Installer for Ssh {
    async fn probe(&self, ssh: &SshName) -> std::result::Result<Probe, SshError> {
        ssh::probe(ssh).await
    }

    async fn artifact(&self, os: &str, arch: &str) -> std::result::Result<Artifact, String> {
        host_artifact(&self.cache, os, arch).await
    }

    async fn apply(
        &self,
        ssh: &SshName,
        plan: &Plan,
        artifact: &Artifact,
        force: bool,
        progress: &Progress<'_>,
    ) -> std::result::Result<ServiceKind, SshError> {
        ssh::apply(ssh, plan, artifact, force, progress).await
    }

    async fn pair(
        &self,
        ssh: &SshName,
        plan: &Plan,
        device: &str,
    ) -> std::result::Result<Paired, SshError> {
        ssh::pair(ssh, plan, device).await
    }

    async fn uninstall(
        &self,
        ssh: &SshName,
        erase: bool,
        force: bool,
    ) -> std::result::Result<(), SshError> {
        ssh::uninstall(ssh, erase, force).await
    }
}

pub(super) struct Hosts {
    jobs: Mutex<BTreeMap<String, Job>>,
    installer: Mutex<Arc<dyn Installer>>,
}

struct Job {
    shown: HostJob,
    running: bool,
    cancel: CancellationToken,
}

impl Hosts {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            jobs: Mutex::default(),
            installer: Mutex::new(Arc::new(Ssh {
                cache: data_dir.join("hosts"),
            })),
        }
    }
}

enum Work {
    Install,
    Uninstall { erase: bool },
}

/// A machine by what it is called here, and over ssh.
struct Named {
    ssh: SshName,
    /// It is in the list already.
    known: Option<Arc<Remote>>,
}

impl Router {
    /// Has another reach machines over ssh.
    pub fn set_installer(&self, installer: Arc<dyn Installer>) {
        *self.hosts.installer.lock() = installer;
    }

    fn installer(&self) -> Arc<dyn Installer> {
        Arc::clone(&self.hosts.installer.lock())
    }

    /// Who does this: the Manager for what it has and for new machines, else this process.
    fn host_services(&self, id: &str) -> Result<Option<Services>> {
        match self.remote(id) {
            Some(r) => match &r.reach {
                Reach::Via(key) => self.on_machine(key).map(Some),
                _ => Ok(None),
            },
            None => self.at_manager(),
        }
    }

    fn named(&self, id: &str) -> Result<Named> {
        let Some(r) = self.remote(id) else {
            let ssh = SshName::parse(id).map_err(Error::from_display)?;
            let same = |r: &Arc<Remote>| {
                let target = r.saved.lock().target.clone();
                let at = SshName::of_address(&target).ok();
                matches!(r.reach, Reach::Direct) && at.is_some_and(|(name, _)| name == ssh)
            };
            let known = self.remotes().into_iter().find(same);
            return Ok(Named { ssh, known });
        };
        let m = r.machine();
        let name = match m.ssh.is_empty() {
            true => Err(Error::new(format!(
                "{} has no ssh name. Give it one in its settings, or update it the way it was installed.",
                m.name
            ))),
            false => SshName::parse(&m.ssh).map_err(Error::from_display),
        }?;
        Ok(Named {
            ssh: name,
            known: Some(r),
        })
    }

    /// The words of an error, and after an empty line what to do.
    pub(super) fn ssh_error(&self, name: &SshName, e: &SshError) -> Error {
        let next = e.next_step(name, &self.opts.device_name);
        Error::new(match next {
            Some(next) => format!("{e}\n\n{next}"),
            None => e.to_string(),
        })
    }

    async fn looked(&self, n: &Named) -> Result<(Probe, Plan)> {
        let installer = self.installer();
        let failed = |e: SshError| self.ssh_error(&n.ssh, &e);
        let probe = installer.probe(&n.ssh).await.map_err(failed)?;
        let plan = ssh::plan_for(&probe, APP_VERSION, PROTOCOL, false).map_err(failed)?;
        // One that was revoked there has to pair again.
        let paired = n.known.as_ref().is_some_and(|r| !r.refused());
        let device = (!paired).then_some(&*self.opts.device_name);
        Ok((probe, plan.for_device(device)))
    }

    async fn plan_host(&self, id: &str) -> Result<HostPlan> {
        let n = self.named(id)?;
        let (probe, plan) = self.looked(&n).await?;
        let (action, from) = match &plan.action {
            Action::Install => ("install", String::new()),
            Action::Update { from } => ("update", from.clone()),
            Action::Start => ("start", String::new()),
            Action::Pair => ("pair", String::new()),
        };
        let mut blocked = plan.blocked.clone().unwrap_or_default();
        if blocked.is_empty() && plan.action != Action::Pair {
            let found = self.installer().artifact(&probe.os, &probe.arch).await;
            blocked = found.err().unwrap_or_default();
        }
        let host = probe.host.as_ref();
        Ok(HostPlan {
            action: action.into(),
            system: probe.name.clone(),
            version: match (&plan.action, host) {
                (Action::Pair, Some(h)) => h.version.clone(),
                _ => plan.version.clone(),
            },
            from,
            manager: self.opts.device_name.clone(),
            changes: plan.changes,
            notes: plan.notes,
            blocked,
            working: host.map_or(0, |h| h.running),
        })
    }

    async fn plan_uninstall(&self, id: &str, erase: bool) -> Result<HostPlan> {
        let n = self.named(id)?;
        let probe = self.installer().probe(&n.ssh).await;
        let probe = probe.map_err(|e| self.ssh_error(&n.ssh, &e))?;
        if !probe.ours() {
            return Err(Error::new(
                "recur-host there was not installed over ssh by Recur. Remove it the way it was installed.",
            ));
        }
        let host = probe.host.as_ref();
        let there = n.known.as_ref().map_or(0, |r| {
            let rows = r.rows.lock();
            rows.workspaces
                .iter()
                .filter(|w| !w.archived && !w.is_main)
                .count()
        });
        let mut notes = Vec::new();
        if there > 0 {
            let s = if there == 1 { "" } else { "s" };
            notes.push(match erase {
                true => format!("{there} workspace{s} there will be deleted. Only what is pushed or backed up elsewhere is kept."),
                false => format!("{there} workspace{s} there stay on disk but are hidden until Recur runs there again."),
            });
        }
        Ok(HostPlan {
            action: "uninstall".into(),
            system: probe.name.clone(),
            version: String::new(),
            from: host.map(|h| h.version.clone()).unwrap_or_default(),
            manager: self.opts.device_name.clone(),
            changes: uninstall_changes(&probe, erase),
            notes,
            blocked: String::new(),
            working: host.map_or(0, |h| h.running),
        })
    }

    fn start_job(&self, id: &str, work: Work, changes: &[String], force: bool) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let cancel = CancellationToken::new();
        {
            let mut jobs = self.hosts.jobs.lock();
            if let Some(j) = jobs.get(id).filter(|j| j.running) {
                // Forcing what waits for agents takes its place.
                if !(force && j.shown.busy) {
                    return Err(Error::new("that is going on already"));
                }
                j.cancel.cancel();
            }
            let shown = HostJob {
                id: id.to_owned(),
                step: "Looking at it".into(),
                ..HostJob::default()
            };
            let job = Job {
                shown,
                running: true,
                cancel: cancel.clone(),
            };
            jobs.insert(id.to_owned(), job);
        }
        let (id, changes) = (id.to_owned(), changes.to_vec());
        self.handle.spawn(async move {
            let done = tokio::select! {
                r = me.work(&id, work, &changes, force, &cancel) => r,
                () = cancel.cancelled() => Err(Error::new(
                    "Cancelled. What had begun there may still finish; looking again shows it.",
                )),
            };
            me.host_job(&id, &cancel, |j| {
                j.running = false;
                match done {
                    Ok(machine) => (j.shown.done, j.shown.machine) = (true, machine),
                    Err(e) => j.shown.error = e.message,
                }
                j.shown.busy = false;
            });
        });
        Ok(())
    }

    /// Changes a job, unless another took its place.
    fn host_job(&self, id: &str, whose: &CancellationToken, f: impl FnOnce(&mut Job)) {
        {
            let mut jobs = self.hosts.jobs.lock();
            let Some(j) = jobs.get_mut(id).filter(|j| j.cancel == *whose) else {
                return;
            };
            f(j);
        }
        self.publish(AppEvent::MachinesChanged(MachinesChanged::default()));
    }

    async fn work(
        &self,
        id: &str,
        work: Work,
        changes: &[String],
        force: bool,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let n = self.named(id)?;
        let step = |s: &str| {
            self.host_job(id, cancel, |j| {
                s.clone_into(&mut j.shown.step);
                j.shown.busy = false;
            });
        };
        let agreed = |now: &[String]| match now == changes {
            true => Ok(()),
            false => Err(Error::new(
                "What would change there is different now. Look at it again.",
            )),
        };
        let failed = |e: SshError| self.ssh_error(&n.ssh, &e);
        let installer = self.installer();
        loop {
            let done = match &work {
                Work::Install => {
                    let (probe, plan) = self.looked(&n).await?;
                    agreed(&plan.changes)?;
                    self.put_host(&n, &probe, &plan, force, &step).await
                }
                Work::Uninstall { erase } => {
                    agreed(&self.plan_uninstall(id, *erase).await?.changes)?;
                    step("Stopping and removing it");
                    installer.uninstall(&n.ssh, *erase, force).await
                }
            };
            match done {
                Ok(()) => break,
                Err(SshError::Busy(_)) => {}
                Err(e) => return Err(failed(e)),
            }
            self.host_job(id, cancel, |j| {
                j.shown.step = "Waiting until its agents are done".into();
                j.shown.busy = true;
            });
            loop {
                tokio::time::sleep(DRAIN).await;
                let probe = installer.probe(&n.ssh).await.map_err(failed)?;
                if probe.host.is_none_or(|h| h.running == 0) {
                    break;
                }
            }
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        match work {
            Work::Uninstall { .. } => {
                if let Some(r) = n.known {
                    me.forget_machine(r).await?;
                }
                Ok(String::new())
            }
            Work::Install => {
                if let Some(r) = n.known.as_ref().filter(|r| !r.refused()) {
                    if let Ok(c) = r.client() {
                        c.retry_now();
                    }
                    return Ok(r.key.clone());
                }
                step("Pairing");
                let (_, plan) = self.looked(&n).await?;
                let device = &self.opts.device_name;
                let paired = installer
                    .pair(&n.ssh, &plan, device)
                    .await
                    .map_err(failed)?;
                let saved = Saved {
                    id: paired.runner.machine,
                    name: paired.name,
                    target: paired.runner.address,
                    device: paired.device,
                    ..Saved::default()
                };
                let token = paired.runner.token.expose().to_owned();
                Ok(me.paired(saved, token).await?.key)
            }
        }
    }

    async fn put_host(
        &self,
        n: &Named,
        probe: &Probe,
        plan: &Plan,
        force: bool,
        step: &Progress<'_>,
    ) -> std::result::Result<(), SshError> {
        if let Some(b) = &plan.blocked {
            return Err(SshError::Unsupported(b.clone()));
        }
        if plan.action == Action::Pair {
            return Ok(());
        }
        let installer = self.installer();
        let artifact = installer.artifact(&probe.os, &probe.arch).await;
        let artifact = artifact.map_err(SshError::Failed)?;
        installer
            .apply(&n.ssh, plan, &artifact, force, step)
            .await
            .map(|_| ())
    }
}

impl Router {
    pub(super) async fn manager_plan_host(&self, id: &str) -> Result<HostPlan> {
        if let Some(s) = self.host_services(id)? {
            return s.manager.plan_host(id).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = id.to_owned();
        let planned = self
            .handle
            .spawn(async move { me.plan_host(&id).await })
            .await;
        planned.map_err(Error::from_display)?
    }

    pub(super) async fn manager_install_host(
        &self,
        id: &str,
        changes: &[String],
        force: bool,
    ) -> Result<()> {
        match self.host_services(id)? {
            Some(s) => s.manager.install_host(id, changes, force).await,
            None => self.start_job(id, Work::Install, changes, force),
        }
    }

    pub(super) async fn manager_plan_uninstall(
        &self,
        machine: &str,
        erase: bool,
    ) -> Result<HostPlan> {
        if let Some(s) = self.host_services(machine)? {
            return s.manager.plan_uninstall(machine, erase).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = machine.to_owned();
        let planned = self
            .handle
            .spawn(async move { me.plan_uninstall(&id, erase).await })
            .await;
        planned.map_err(Error::from_display)?
    }

    pub(super) async fn manager_uninstall_host(
        &self,
        machine: &str,
        erase: bool,
        force: bool,
    ) -> Result<()> {
        if let Some(s) = self.host_services(machine)? {
            return s.manager.uninstall_host(machine, erase, force).await;
        }
        let plan = self.plan_uninstall(machine, erase).await?;
        if self.remote(machine).is_none_or(|r| r.saved.lock().manager) {
            return Err(Error::new("that is the Manager. Leave it first."));
        }
        self.start_job(machine, Work::Uninstall { erase }, &plan.changes, force)
    }

    pub(super) async fn manager_host_jobs(&self) -> Result<Vec<HostJob>> {
        let mut all: Vec<HostJob> = {
            let jobs = self.hosts.jobs.lock();
            jobs.values().map(|j| j.shown.clone()).collect()
        };
        if let Ok(Some(s)) = self.at_manager() {
            all.extend(s.manager.host_jobs().await.unwrap_or_default());
        }
        Ok(all)
    }

    pub(super) async fn manager_cancel_host_job(&self, id: &str) -> Result<()> {
        {
            let mut jobs = self.hosts.jobs.lock();
            match jobs.get(id) {
                Some(j) if j.running => {
                    j.cancel.cancel();
                    return Ok(());
                }
                Some(_) => {
                    jobs.remove(id);
                    return Ok(());
                }
                None => {}
            }
        }
        match self.at_manager()? {
            Some(s) => s.manager.cancel_host_job(id).await,
            None => Ok(()),
        }
    }
}
