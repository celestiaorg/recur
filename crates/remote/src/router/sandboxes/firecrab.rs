//! Setting Firecrab up on a Linux server for a provider, or on the Manager's own machine.

use recur_runners::firecrab::setup;
use recur_runners::ssh::{SshError, SshName};
use recur_services::api::SandboxSetup;

use super::incus::shown;
use super::*;

impl Router {
    /// An empty `host` is the Manager's own machine.
    fn firecrab_at(host: &str) -> Result<Option<SshName>> {
        match host.trim() {
            "" => Ok(None),
            h => Self::ssh_name(h).map(Some),
        }
    }

    pub(in crate::router) async fn manager_plan_firecrab(
        &self,
        host: &str,
    ) -> Result<SandboxSetup> {
        if let Some(s) = self.at_manager()? {
            return s.manager.plan_firecrab(host).await;
        }
        let at = Self::firecrab_at(host)?;
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        self.in_task(async move {
            let p = setup::probe(at.as_ref()).await;
            let p = p.map_err(|e| me.setup_error(at.as_ref(), &e))?;
            let s = setup::plan(&p, at.is_some());
            let t = setup::terminal(at.as_ref(), &s);
            Ok(shown(s, t))
        })
        .await
    }

    pub(in crate::router) async fn manager_set_up_firecrab(
        &self,
        host: &str,
        commands: &[String],
    ) -> Result<SandboxSetup> {
        if let Some(s) = self.at_manager()? {
            return s.manager.set_up_firecrab(host, commands).await;
        }
        let at = Self::firecrab_at(host)?;
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let agreed = recur_runners::incus::setup::Setup {
            commands: commands.to_vec(),
            ..Default::default()
        };
        self.in_task(async move {
            let done = setup::apply(at.as_ref(), &agreed).await;
            let done = done.map_err(|e| me.setup_error(at.as_ref(), &e))?;
            let t = setup::terminal(at.as_ref(), &done);
            Ok(shown(done, t))
        })
        .await
    }

    fn setup_error(&self, at: Option<&SshName>, e: &SshError) -> Error {
        match at {
            Some(ssh) => self.ssh_error(ssh, e),
            None => Error::new(e.to_string()),
        }
    }
}
