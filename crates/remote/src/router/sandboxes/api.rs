//! The `manager.*` calls about sandboxes. A client whose Manager is another machine has that
//! answer them.

use super::life::{Stop, provider_item};
use super::*;

use recur_services::api::{DockerContext, SandboxPrice, SandboxSettings, SandboxStart};

impl From<Stop> for Error {
    fn from(s: Stop) -> Self {
        match s {
            Stop::Again(m) | Stop::Off(m) => Error::new(m),
        }
    }
}

fn trimmed(s: &str, max: usize) -> Result<String> {
    let s: String = s.trim().chars().filter(|c| !c.is_control()).collect();
    match s.chars().count() {
        0 => Err(Error::new("Name is required.")),
        n if n > max => Err(Error::new("Name is too long.")),
        _ => Ok(s),
    }
}

fn domain_ok(d: &str) -> bool {
    let d = d.strip_prefix("*.").unwrap_or(d);
    d.contains('.')
        && d.len() <= 253
        && d.split('.').all(|l| {
            !l.is_empty()
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// What a profile may say.
fn checked(mut p: SandboxProfile) -> Result<SandboxProfile> {
    p.name = trimmed(&p.name, 40)?;
    for d in &mut p.domains {
        *d = d.trim().to_ascii_lowercase();
    }
    p.domains.retain(|d| !d.is_empty());
    p.domains.dedup();
    if let Some(bad) = p.domains.iter().find(|d| !domain_ok(d)) {
        return Err(Error::new(format!("{bad} isn't a valid domain.")));
    }
    let within = |n: i64, min: i64, max: i64, what: &str| match (min..=max).contains(&n) {
        true => Ok(()),
        false => Err(Error::new(format!(
            "{what} must be between {min} and {max}."
        ))),
    };
    within(p.cpus, 1, 32, "CPUs")?;
    within(p.memory_mb, 512, 64 << 10, "Memory (MB)")?;
    within(
        p.run_min,
        5,
        24 * 60,
        "Run time with Recur closed (minutes)",
    )?;
    within(p.cap_min, p.run_min, 7 * 24 * 60, "Max run time (minutes)")?;
    within(p.idle_min, 1, 120, "Sleep after idle (minutes)")?;
    Ok(p)
}

/// An image or region a provider is given, which ends up on a command line.
fn plain(s: &str) -> bool {
    s.len() <= 200
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@".contains(&b))
}

impl Router {
    pub(in crate::router) async fn manager_sandbox_settings(&self) -> Result<SandboxSettings> {
        if let Some(s) = self.at_manager()? {
            return s.manager.sandbox_settings().await;
        }
        let c = self.boxes.config.lock().clone();
        let mut prepared = self.shown_prepared(&c);
        prepared.sort_by(|a, b| (&a.provider, &a.project_id).cmp(&(&b.provider, &b.project_id)));
        Ok(SandboxSettings {
            providers: c.providers,
            checks: c.checks,
            profiles: c.profiles,
            limits: c.limits,
            used: self.boxes.used(),
            orphans: self.boxes.orphans.lock().clone(),
            prepared,
            live: self.boxes.live.lock().clone(),
        })
    }

    pub(in crate::router) async fn manager_save_sandbox_provider(
        &self,
        p: &SandboxProvider,
        key: &str,
    ) -> Result<String> {
        if let Some(s) = self.at_manager()? {
            return s.manager.save_sandbox_provider(p, key).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (p, key) = (p.clone(), key.trim().to_owned());
        self.in_task(async move { me.save_provider(p, key).await })
            .await
    }

    async fn save_provider(self: Arc<Self>, mut p: SandboxProvider, key: String) -> Result<String> {
        p.name = trimmed(&p.name, 40)?;
        p.team = p.team.trim().to_owned();
        p.project = p.project.trim().to_owned();
        p.context = p.context.trim().to_owned();
        p.ssh = p.ssh.trim().to_owned();
        if !p.ssh.is_empty() && !p.context.is_empty() {
            return Err(Error::new("Pick a server or a Docker context, not both."));
        }
        if !p.ssh.is_empty() {
            recur_runners::ssh::SshName::parse(&p.ssh).map_err(Error::from_display)?;
        }
        if p.kind == SandboxKind::Incus && p.ssh.is_empty() {
            return Err(Error::new(
                "Incus needs a server: `user@host` or a host from your ssh config.",
            ));
        }
        (p.image, p.region) = (p.image.trim().to_owned(), p.region.trim().to_owned());
        if !plain(&p.image) || !plain(&p.region) {
            return Err(Error::new("Invalid image or region."));
        }
        if p.vm && p.kind != SandboxKind::Incus {
            return Err(Error::new("Only Incus supports virtual machines."));
        }
        let new = p.id.is_empty();
        let place = |p: &SandboxProvider| {
            let place = [&p.context, &p.ssh, &p.team, &p.project, &p.server];
            (p.kind, place.map(String::clone))
        };
        // What its check found is still so when only its name, image or switch changed.
        let mut moved = new || !key.is_empty();
        if new {
            p.id = random_hex(4);
        } else {
            let old = self.boxes.provider(&p.id);
            let old = old.ok_or_else(|| Error::new("That provider was removed."))?;
            moved |= place(&old) != place(&p);
            // What is there would be looked for where it never was.
            if place(&old) != place(&p) && self.boxes.in_use(&p.id) {
                return Err(Error::new(
                    "This provider still has sandboxes, Start ready snapshots or untracked sandboxes, so its location can't change. Add the new location as a separate provider.",
                ));
            }
            // What starts ready is of another image.
            if (&old.image, old.vm) != (&p.image, p.vm) {
                let prepared: Vec<String> = {
                    let c = self.boxes.config.lock();
                    let of = c.prepared.iter().filter(|x| x.provider == p.id);
                    of.map(|x| x.project.clone()).collect()
                };
                for project in prepared {
                    self.drop_prepared(&p.id, &project).await?;
                }
            }
        }
        if !key.is_empty() {
            self.keep_token(&provider_item(&p.id), &key).await?;
        }
        p.has_key = self.secret(&provider_item(&p.id)).is_some();
        match p.kind {
            SandboxKind::Vercel if !p.has_key => {
                return Err(Error::new("Vercel needs an access token."));
            }
            SandboxKind::Sprites if !p.has_key => {
                return Err(Error::new("Sprites needs an API token."));
            }
            SandboxKind::E2b if !p.has_key => {
                return Err(Error::new("E2B needs an API key."));
            }
            SandboxKind::Instabox if !p.has_key => {
                return Err(Error::new("InstaBox needs an API key."));
            }
            _ => {}
        }
        {
            let mut c = self.boxes.config.lock();
            match c.providers.iter_mut().find(|x| x.id == p.id) {
                Some(old) => *old = p.clone(),
                None => c.providers.push(p.clone()),
            }
            if moved {
                c.checks.remove(&p.id);
            }
            // Something to pick under Runs on at once.
            if c.profiles.is_empty() {
                c.profiles.push(SandboxProfile {
                    id: random_hex(4),
                    name: "Standard".into(),
                    ..SandboxProfile::default()
                });
            }
        }
        self.boxes.save_config().await?;
        self.publish_sandboxes();
        Ok(p.id)
    }

    pub(in crate::router) async fn manager_delete_sandbox_provider(&self, id: &str) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.delete_sandbox_provider(id).await;
        }
        if self.boxes.in_use(id) {
            return Err(Error::new(
                "This provider still has sandboxes, Start ready snapshots or untracked sandboxes. Delete those first.",
            ));
        }
        {
            let mut c = self.boxes.config.lock();
            c.providers.retain(|p| p.id != id);
            c.checks.remove(id);
        }
        self.boxes.save_config().await?;
        self.keep_token(&provider_item(id), "").await?;
        self.publish_sandboxes();
        Ok(())
    }

    pub(in crate::router) async fn manager_check_sandbox_provider(
        &self,
        id: &str,
    ) -> Result<SandboxCheck> {
        if let Some(s) = self.at_manager()? {
            return s.manager.check_sandbox_provider(id).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = id.to_owned();
        self.in_task(async move { me.check_provider(&id).await })
            .await
    }

    async fn check_provider(self: Arc<Self>, id: &str) -> Result<SandboxCheck> {
        let check = match self.driver_of(id) {
            Ok((d, _)) => answer(&*d).await,
            Err(Stop::Again(e) | Stop::Off(e)) => SandboxCheck {
                error: e,
                ..SandboxCheck::default()
            },
        };
        let known = {
            let mut c = self.boxes.config.lock();
            let known = c.providers.iter().any(|p| p.id == id);
            if known {
                c.checks.insert(id.to_owned(), check.clone());
            }
            known
        };
        if known {
            self.boxes.save_config().await?;
            self.publish_sandboxes();
            let me = Arc::clone(&self);
            self.handle.spawn(async move { me.sweep_boxes().await });
        }
        Ok(check)
    }

    pub(in crate::router) async fn manager_probe_sandbox_provider(
        &self,
        p: &SandboxProvider,
    ) -> Result<SandboxCheck> {
        if let Some(s) = self.at_manager()? {
            return s.manager.probe_sandbox_provider(p).await;
        }
        let d = self.driver_for(p).map_err(Error::from)?;
        self.in_task(async move { Ok(answer(&*d).await) }).await
    }

    pub(in crate::router) async fn manager_docker_contexts(&self) -> Result<Vec<DockerContext>> {
        if let Some(s) = self.at_manager()? {
            return s.manager.docker_contexts().await;
        }
        let all = self.in_task(async {
            recur_runners::docker::contexts()
                .await
                .map_err(Error::from_display)
        });
        Ok(all
            .await?
            .into_iter()
            .map(|c| DockerContext {
                name: c.name,
                endpoint: c.endpoint,
                current: c.current,
            })
            .collect())
    }

    pub(in crate::router) async fn manager_save_sandbox_profile(
        &self,
        p: &SandboxProfile,
    ) -> Result<String> {
        if let Some(s) = self.at_manager()? {
            return s.manager.save_sandbox_profile(p).await;
        }
        let mut p = checked(p.clone())?;
        let known = self
            .boxes
            .config
            .lock()
            .profiles
            .iter()
            .any(|x| x.id == p.id);
        if p.id.is_empty() {
            p.id = random_hex(4);
        } else if !known {
            return Err(Error::new("That profile was removed."));
        }
        {
            let mut c = self.boxes.config.lock();
            match c.profiles.iter_mut().find(|x| x.id == p.id) {
                Some(old) => *old = p.clone(),
                None => c.profiles.push(p.clone()),
            }
        }
        self.boxes.save_config().await?;
        // A box keeps the size and network it was made with; the rest may change.
        let ids: Vec<String> = self.boxes.jobs.lock().keys().cloned().collect();
        for id in ids {
            let same = |r: &Record| r.profile.id == p.id;
            if self.boxes.record(&id).is_some_and(|r| same(&r)) {
                let write = self.boxes.write(&id, |r| {
                    let made = r.profile.clone();
                    r.profile = SandboxProfile {
                        cpus: made.cpus,
                        memory_mb: made.memory_mb,
                        network: made.network,
                        domains: made.domains,
                        ..p.clone()
                    };
                });
                write.await?;
            }
        }
        self.publish_sandboxes();
        Ok(p.id)
    }

    pub(in crate::router) async fn manager_delete_sandbox_profile(&self, id: &str) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.delete_sandbox_profile(id).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = id.to_owned();
        self.in_task(async move {
            let known = me.boxes.config.lock().profiles.iter().any(|p| p.id == id);
            if !known {
                return Ok(());
            }
            // Its sandboxes stay as they are.
            me.boxes.config.lock().profiles.retain(|p| p.id != id);
            me.boxes.save_config().await?;
            me.publish_sandboxes();
            Ok(())
        })
        .await
    }

    pub(in crate::router) async fn manager_set_sandbox_limits(
        &self,
        l: &SandboxLimits,
    ) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.set_sandbox_limits(l).await;
        }
        if l.at_once < 1 || l.at_once > 100 || l.month_hours < 0 || l.month_hours > 100_000 {
            return Err(Error::new(
                "Invalid limits: sandboxes at once must be 1 to 100, hours a month 0 to 100000.",
            ));
        }
        self.boxes.config.lock().limits = l.clone();
        self.boxes.save_config().await?;
        self.publish_sandboxes();
        Ok(())
    }

    pub(in crate::router) async fn manager_delete_sandbox_orphan(
        &self,
        provider: &str,
        name: &str,
    ) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.delete_sandbox_orphan(provider, name).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (provider, name) = (provider.to_owned(), name.to_owned());
        self.in_task(async move {
            // Only what is nobody's: one on record is deleted as a sandbox.
            let listed = {
                let orphans = me.boxes.orphans.lock();
                orphans
                    .iter()
                    .any(|o| o.provider == provider && o.name == name)
            };
            if !listed || me.knows_box(&provider, &name) {
                return Err(Error::new("Sandbox not found."));
            }
            let (d, at) = me.driver_of(&provider)?;
            let gone = d.delete(&name).await;
            gone.map_err(|e| Error::new(said(&e, &at)))?;
            me.boxes
                .orphans
                .lock()
                .retain(|o| o.provider != provider || o.name != name);
            me.publish_sandboxes();
            Ok(())
        })
        .await
    }

    pub(in crate::router) async fn manager_prepare_sandbox(
        &self,
        provider: &str,
        project: &str,
    ) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.prepare_sandbox(provider, project).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (provider, project) = (provider.to_owned(), project.to_owned());
        self.in_task(async move { me.begin_preparing(provider, project).await })
            .await
    }

    pub(in crate::router) async fn manager_delete_prepared_sandbox(
        &self,
        provider: &str,
        project: &str,
    ) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.delete_prepared_sandbox(provider, project).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let (provider, project) = (provider.to_owned(), project.to_owned());
        self.in_task(async move { me.drop_prepared(&provider, &project).await })
            .await
    }

    pub(in crate::router) async fn manager_start_sandbox(
        &self,
        start: &SandboxStart,
    ) -> Result<String> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let mut start = start.clone();
        let Some(s) = self.at_manager()? else {
            return self.in_task(me.begin_box_of(start)).await;
        };
        self.in_task(async move {
            // The Manager does all of it, so it has the code first.
            if start.workspace_id.is_empty()
                && let Some(manager) = me.manager_remote()
            {
                let project = start.start.project_id.clone();
                let there = me.ensure_project(&manager.key, &project).await?;
                let from = me.services_for(&project)?;
                let base = match start.start.base_branch.trim() {
                    "" => from.projects.get_project(&project).await?.base_branch,
                    b => b.to_owned(),
                };
                let tip = from.projects.branch_tip(&project, &base).await?;
                let at_manager = recur_domain::machine_of(&project) == Some(&*manager.key);
                if !at_manager {
                    let sent = me.send_base(&project, &manager.key, &there, &base, &tip);
                    // Its own checkout may be in use: then it has what it has.
                    if let Err(e) = sent.await {
                        tracing::info!("the base at the Manager: {e}");
                    }
                }
                start.start.project_id = there;
                start.start.base_branch = base;
            }
            s.manager.start_sandbox(&start).await
        })
        .await
    }

    async fn begin_box_of(self: Arc<Self>, start: SandboxStart) -> Result<String> {
        self.begin_box(start).await
    }

    pub(in crate::router) async fn manager_sandbox_action(
        &self,
        id: &str,
        action: SandboxAction,
    ) -> Result<()> {
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        if self.boxes.of_workspace(id).is_none()
            && let Some(s) = self.at_manager()?
        {
            return s.manager.sandbox_action(id, action).await;
        }
        let id = id.to_owned();
        self.in_task(async move { me.act_on_box(&id, action).await })
            .await
    }

    async fn act_on_box(self: Arc<Self>, id: &str, action: SandboxAction) -> Result<()> {
        use Phase as P;
        let none = || Error::new("This workspace isn't in a sandbox.");
        let rec = self.boxes.of_workspace(id).ok_or_else(none)?;
        let id = rec.workspace.as_str();
        let no = |m: &str| Err(Error::new(m));
        use SandboxAction as A;
        if self.is_moving(id) && !matches!(action, A::Cancel | A::Keep | A::Wake) {
            return no("This workspace is being moved.");
        }
        match (action, rec.phase) {
            (SandboxAction::Wake, P::Asleep | P::Deleted) => {
                return self.wake_box(id).await.map(drop);
            }
            (SandboxAction::Wake, P::Up | P::Waking | P::Starting) => {}
            (SandboxAction::Keep, P::Up) => {
                let until = now_ms() + HOUR;
                self.boxes.write(id, |r| r.keep_until = until).await?;
            }
            (SandboxAction::Sleep, P::Up) => {
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Sleeping;
                    r.stop = true;
                    r.why.clear();
                });
                write.await?;
            }
            // It goes back to sleep once it is up; what waited for it is told why.
            (SandboxAction::Sleep, P::Waking) if !rec.collecting => {
                let write = self.boxes.write(id, |r| {
                    r.stop = true;
                    r.why = "Put back to sleep while waking.".into();
                });
                write.await?;
            }
            (SandboxAction::Sleep, P::Asleep | P::Sleeping | P::Deleted)
            | (SandboxAction::Delete, P::Deleted | P::Deleting)
            | (SandboxAction::Discard, P::Deleted) => {}
            // What its deletion waits for is let go of.
            (SandboxAction::Discard, P::Deleting) => {
                self.boxes.advance(&rec, |r| r.discard = true).await?;
            }
            (SandboxAction::Delete, P::Up | P::Asleep) => {
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Deleting;
                    r.discard = false;
                });
                write.await?;
            }
            (SandboxAction::Discard, P::Up | P::Asleep | P::Failed) => {
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Deleting;
                    r.discard = true;
                });
                write.await?;
            }
            // A person's removal discards it, with no save first: its row goes, its box is
            // deleted where there is one, and its saves stay a week.
            (SandboxAction::Remove, P::Asleep | P::Deleted | P::Lost) => {
                for w in &self.owned(&rec) {
                    self.saver.gone(w).await;
                }
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Gone;
                    r.removed = true;
                });
                write.await?;
            }
            // Its box is gone: it goes on from its newest save in a new one.
            (SandboxAction::Retry, P::Lost) if self.saver.keeps(id) => {
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Deleted;
                    (r.name, r.asked, r.unsaved) = (String::new(), false, false);
                });
                write.await?;
                return self.wake_box(id).await.map(drop);
            }
            (SandboxAction::Retry, P::Failed) => {
                let _one = self.boxes.starting.lock().await;
                if let Some(why) = self.boxes.at_limit(id) {
                    return Err(Error::new(why));
                }
                self.renew_cancel(id);
                let write = self.boxes.write(id, |r| {
                    r.phase = P::Starting;
                    r.began = now_ms();
                    r.why.clear();
                });
                write.await?;
            }
            (SandboxAction::Cancel, P::Failed | P::Starting) if self.committed(&rec) => {
                return no(
                    "The agent may already be running. Let the sandbox finish starting (or retry), then delete it.",
                );
            }
            (SandboxAction::Cancel, P::Failed) => {
                self.boxes.write(id, |r| r.phase = P::Gone).await?;
            }
            (SandboxAction::Cancel, P::Starting) => {
                if let Some(j) = self.boxes.jobs.lock().get(id) {
                    j.cancel.cancel();
                }
            }
            (_, P::Starting) => return no("Still starting."),
            (_, P::Lost) => return no("Sandbox lost."),
            (_, P::Gone) => return Err(none()),
            _ => return no("Sandbox is busy. Try again in a moment."),
        }
        self.boxes.nudge(id);
        Ok(())
    }

    fn renew_cancel(&self, id: &str) {
        if let Some(j) = self.boxes.jobs.lock().get_mut(id) {
            j.cancel = CancellationToken::new();
        }
    }

    /// Views poll what they ask off the runtime, and may stop: what was begun is finished.
    pub(super) async fn in_task<T: Send + 'static>(
        &self,
        f: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        self.handle.spawn(f).await.map_err(Error::from_display)?
    }

    pub(in crate::router) async fn manager_try_sandbox_provider(&self, id: &str) -> Result<()> {
        if let Some(s) = self.at_manager()? {
            return s.manager.try_sandbox_provider(id).await;
        }
        let me = self.me.upgrade().ok_or_else(|| Error::new("closing"))?;
        let id = id.to_owned();
        self.in_task(async move { me.begin_trying(id).await }).await
    }
}

/// What a provider says of itself. Its error is meant for the row of that provider, which names it.
async fn answer(d: &dyn Driver) -> SandboxCheck {
    use driver::Error as E;
    let a = match d.check().await {
        Ok(a) => a,
        Err(e) => {
            return SandboxCheck {
                error: match e {
                    E::Auth(m) => format!("Key rejected: {m}\n\nUpdate it with Edit."),
                    e => e.to_string(),
                },
                ..SandboxCheck::default()
            };
        }
    };
    let caps = d.capabilities();
    let prices = a.prices.iter().map(|p| SandboxPrice {
        what: p.what.to_owned(),
        usd: p.usd,
        per: p.per.to_owned(),
    });
    SandboxCheck {
        name: a.name,
        running: a.running as i64,
        prices: prices.collect(),
        prices_url: a.prices_url.to_owned(),
        max_run_min: caps.max_run.map_or(0, |m| m.as_secs() as i64 / 60),
        limits_network: caps.limits_network,
        stops_when_done: caps.stops_when_done,
        snapshots: caps.snapshots,
        no_vms: a.no_vms,
        error: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_profile_may_say() {
        let p = || SandboxProfile {
            name: " Docker ".into(),
            domains: vec!["Example.com ".into(), String::new()],
            ..SandboxProfile::default()
        };
        let good = checked(p()).unwrap();
        assert_eq!(
            (&*good.name, &good.domains[..]),
            ("Docker", &["example.com".to_owned()][..])
        );
        let bad = |f: &dyn Fn(&mut SandboxProfile)| {
            let mut p = p();
            f(&mut p);
            assert!(checked(p).is_err());
        };
        bad(&|p| p.name = " ".into());
        bad(&|p| p.domains = vec!["localhost".into()]);
        bad(&|p| p.domains = vec!["http://x.y".into()]);
        bad(&|p| p.cpus = 0);
        bad(&|p| p.run_min = 1);
        bad(&|p| p.cap_min = p.run_min - 1);
        bad(&|p| p.idle_min = 0);
        assert!(!plain("-v /:/host") && !plain("a b") && plain("ghcr.io/me/box:1"));
    }
}
