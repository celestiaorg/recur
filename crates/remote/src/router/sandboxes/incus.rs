//! Setting Incus up on a server for a provider, and taking what Recur made there off again.

use recur_runners::incus::{Incus, setup};
use recur_runners::ssh::SshName;
use recur_services::api::{SandboxLine, SandboxSetup};

use super::*;

/// What a client shows; `terminal` is the line that runs it where sudo asks a password.
pub(super) fn shown(s: setup::Setup, terminal: String) -> SandboxSetup {
    let found = s.found.iter().map(|(what, ok, it)| SandboxLine {
        what: what.clone(),
        as_assumed: Some(*ok),
        found: it.clone(),
    });
    SandboxSetup {
        system: s.system.clone(),
        found: found.collect(),
        terminal: match s.commands.is_empty() || s.sudo {
            true => String::new(),
            false => terminal,
        },
        commands: s.commands,
        sudo: s.sudo,
        notes: s.notes,
        blocked: s.blocked.unwrap_or_default(),
    }
}

impl Router {
    pub(super) fn ssh_name(host: &str) -> Result<SshName> {
        SshName::parse(host).map_err(Error::from_display)
    }

    pub(in crate::router) async fn manager_plan_incus(&self, host: &str) -> Result<SandboxSetup> {
        if let Some(s) = self.at_manager()? {
            return s.manager.plan_incus(host).await;
        }
        let ssh = Self::ssh_name(host)?;
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.in_task(async move {
            let p = setup::probe(&ssh).await;
            let p = p.map_err(|e| me.ssh_error(&ssh, &e))?;
            let s = setup::plan(&p);
            let t = s.terminal(&ssh);
            Ok(shown(s, t))
        })
        .await
    }

    pub(in crate::router) async fn manager_set_up_incus(
        &self,
        host: &str,
        commands: &[String],
    ) -> Result<SandboxSetup> {
        if let Some(s) = self.at_manager()? {
            return s.manager.set_up_incus(host, commands).await;
        }
        let ssh = Self::ssh_name(host)?;
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let agreed = setup::Setup {
            commands: commands.to_vec(),
            ..setup::Setup::default()
        };
        self.in_task(async move {
            let done = setup::apply(&ssh, &agreed).await;
            let done = done.map_err(|e| me.ssh_error(&ssh, &e))?;
            let t = done.terminal(&ssh);
            Ok(shown(done, t))
        })
        .await
    }

    pub(in crate::router) async fn manager_remove_incus(
        &self,
        provider: &str,
        boxes: bool,
    ) -> Result<Vec<String>> {
        if let Some(s) = self.at_manager()? {
            return s.manager.remove_incus(provider, boxes).await;
        }
        let p = self.boxes.provider(provider);
        let p = p.ok_or_else(|| Error::new("That provider was removed."))?;
        if p.kind != SandboxKind::Incus {
            return Err(Error::new("Not an Incus server."));
        }
        if self.boxes.in_use(provider) {
            return Err(Error::new(
                "This server still has sandboxes, Start ready snapshots or untracked sandboxes. Delete them first. Deleting a sandbox backs up its work.",
            ));
        }
        let manager = self.opts.machine_id.clone();
        let manager = manager.ok_or_else(|| Error::new("this machine has no ID yet"))?;
        let d = Incus::new(&p.ssh, &manager).map_err(Error::from_display)?;
        let mut gone = self
            .in_task(async move { d.remove_all(boxes).await.map_err(Error::from_display) })
            .await?;
        gone.push(format!(
            "Incus is still installed on {}. To remove it, run on that host: sudo apt remove incus (or sudo dnf remove incus).",
            p.ssh
        ));
        Ok(gone)
    }
}
