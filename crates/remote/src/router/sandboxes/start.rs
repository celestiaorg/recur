//! Making a box and giving it its workspace. Every step may be repeated.

use super::life::{Stepped, Stop, box_name, ms_of};
use super::*;
use crate::git_signing;

use recur_domain::{Project, REDACTED, Settings};
use recur_runners::driver::{Access, DEFAULT_DOMAINS, File, Network, Size, Source, Spec, retrying};
use recur_runners::provision::{self, Identity};
use recur_services::api::{MoveStep, SandboxStart};

use super::super::remote::Saved;
use super::super::rows::Lists;

impl Router {
    /// Puts a new sandbox on record and begins it. Returns its workspace's id.
    pub(super) async fn begin_box(self: &Arc<Self>, s: SandboxStart) -> Result<String> {
        if self.boxes.drivers.get().is_none() {
            return Err(Error::new("Sandboxes aren't available in this Recur."));
        }
        let profile = {
            let c = self.boxes.config.lock();
            c.profiles.iter().find(|p| p.id == s.profile).cloned()
        };
        let profile = profile.ok_or_else(|| Error::new("That profile was removed."))?;
        match self.boxes.provider(&s.provider) {
            None => return Err(Error::new("That provider was removed.")),
            Some(p) if p.off => return Err(Error::new("That provider is turned off.")),
            Some(_) => {}
        }
        let moving_in = !s.workspace_id.is_empty();
        let own = self.boxes.record(&s.workspace_id);
        if !s.fork
            && let Some(rec) = own.filter(|r| r.phase != Phase::Gone)
        {
            return self
                .move_box(rec, s.provider.clone(), profile, s.stop)
                .await;
        }
        let (id, project, row) = match moving_in {
            true => {
                let mut id = s.workspace_id.clone();
                if s.fork {
                    id = self.forked(&id).await?;
                }
                self.box_to_move(&id).await?
            }
            false => (String::new(), s.start.project_id.clone(), None),
        };
        let join_key = self.joined_project(&project).await?;
        let base = s.start.base_branch.trim();
        let tip = match moving_in {
            true => String::new(),
            false => self.base_tip(&project, base).await?,
        };
        let id = match moving_in {
            true => id,
            false => self.new_box_id(&project).await?,
        };
        let _one = self.boxes.starting.lock().await;
        if let Some(why) = self.boxes.at_limit("").or_else(|| self.boxes.too_many()) {
            return Err(Error::new(why));
        }
        for _ in 0..100 {
            // What is left of one it was in before.
            let old = self.boxes.record(&id);
            if old.is_none_or(|r| r.phase != Phase::Gone) {
                break;
            }
            self.boxes.nudge(&id);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if self.boxes.of_workspace(&id).is_some() {
            return Err(Error::new("This workspace already has a sandbox."));
        }
        let who = Identity::new();
        // The token first: a record without one could not be gone on with.
        self.keep_token(&who.machine, who.token.expose()).await?;
        let title = match &row {
            Some(w) => super::super::moves::title(w),
            None => start_title(&s.start),
        };
        let record = Record {
            workspaces: vec![id.clone()],
            machine: who.machine.clone(),
            name: box_name(),
            provider: s.provider.clone(),
            row: (!moving_in).then(|| new_row(&id, &s.start, &title)),
            start: (!moving_in).then(|| WorkspaceStart {
                id: id.clone(),
                ..s.start.clone()
            }),
            title,
            project,
            join_key: join_key.clone(),
            base_tip: tip,
            moving_in,
            stop: s.stop,
            made: now_ms(),
            began: now_ms(),
            workspace: id.clone(),
            profile,
            ..Record::default()
        };
        self.put_box(record).await?;
        self.fault("sbx:recorded").await;
        self.add_box_machine(&id).await?;
        if !moving_in {
            let key = machine_key(&who.machine).unwrap_or_default();
            self.place_workspace(&id, &key, 0).await?;
        }
        self.run_box(id.clone());
        Ok(id)
    }

    async fn put_box(&self, record: Record) -> Result<()> {
        let id = record.workspace.clone();
        let json = || serde_json::to_vec(&record);
        self.boxes.durable(self.boxes.file(&id), json).await?;
        let job = Job {
            record,
            now: String::new(),
            trouble: None,
            wake: Arc::default(),
            cancel: CancellationToken::new(),
            running: false,
            updated: false,
        };
        self.boxes.jobs.lock().insert(id, job);
        self.boxes.changed();
        Ok(())
    }

    /// The machine a box is, which is in no list of machines.
    async fn add_box_machine(self: &Arc<Self>, id: &str) -> Result<()> {
        let rec = self.boxes.record(id);
        let rec = rec.ok_or_else(|| Error::new("sandbox not found"))?;
        let key = rec.key();
        if self.remote(&key).is_none() {
            let saved = Saved {
                id: rec.machine.clone(),
                name: rec.profile.name.clone(),
                sandbox: Some(rec.join_key.clone()),
                ..Saved::default()
            };
            let r = Remote::new(self, key, saved, None);
            self.machines.write().push(Arc::clone(&r));
            r.connect(&self.handle, self.secret(&rec.machine).unwrap_or_default());
            self.save_machines().await?;
        }
        Ok(())
    }

    /// A copy of a workspace beside it, with its changes and all of its first chat.
    async fn forked(self: &Arc<Self>, id: &str) -> Result<String> {
        const CHAT: &str = "PA";
        let s = self.services();
        let items = s.workspaces.workspace_chat_items(id, CHAT).await?;
        let last = items.iter().rev().find(|i| !i.message_id.is_empty());
        let last = last.ok_or_else(|| {
            Error::new("No finished turn to copy. Move the workspace into the sandbox instead.")
        })?;
        let at = last.message_id.clone();
        let made = s.workspaces.fork_workspace_chat_to_workspace(id, CHAT, &at);
        let id = made.await?.id;
        for _ in 0..1200 {
            let w = s.workspaces.get_workspace(&id).await?;
            if !w.last_error.is_empty() {
                return Err(Error::new(w.last_error));
            }
            if w.phase != "creating" && !w.worktree_path.is_empty() {
                return Ok(id);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(Error::new("copy didn't finish within 5 minutes"))
    }

    /// A workspace that can go into a sandbox: its id, project and row.
    async fn box_to_move(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<(String, String, Option<Workspace>)> {
        let from = self.place_of(id).unwrap_or_default();
        let key = self.full_key(&from)?;
        if !self.reaches(&key) {
            return Err(Error::new(format!(
                "{0} doesn't know the machine this workspace is on. Add that machine on {0}.",
                self.opts.device_name
            )));
        }
        let there = self.of(&key)?;
        let w = there.workspaces.get_workspace(id).await?;
        if w.is_main || w.archived {
            return Err(Error::new("This workspace can't be moved."));
        }
        let w = match is_permanent(&w.id) {
            true => w,
            false => {
                let w = there.saves.make_permanent(&w.id).await?;
                match self.remote(&key) {
                    Some(r) => drop(r.fetch(&there, Lists::WORKSPACES).await),
                    None => drop(self.local_workspaces().await),
                }
                w
            }
        };
        Ok((w.id.clone(), w.project_id.clone(), Some(w)))
    }

    /// What joins a project to its other places. One that has nothing gets a link.
    async fn joined_project(&self, project: &str) -> Result<String> {
        let all = self.projects_list_projects().await?;
        let p = all.into_iter().find(|p| p.id == project);
        let p = p.ok_or_else(|| Error::new("no such project"))?;
        if !p.join_key.is_empty() {
            return Ok(p.join_key);
        }
        if !p.is_git {
            return Err(Error::new("only git repositories can run in a sandbox"));
        }
        let link = format!("link:{}", random_hex(16));
        let services = self.services_for(project)?;
        self.link(&services, project, &link).await?;
        if let Ok(list) = self.local.projects.list_projects().await {
            self.know_projects(&list).await;
        }
        Ok(link)
    }

    /// The place whose code of a project a sandbox gets: this machine's when it has it.
    pub(in crate::router) fn services_for(&self, project: &str) -> Result<Services> {
        match recur_domain::machine_of(project) {
            None => Ok(self.local.clone()),
            // What an untrusted box says the code is goes nowhere.
            Some(key) if self.is_box(key) => Err(Error::new(ONLY_A_BOX)),
            Some(key) => self.on_machine(key),
        }
    }

    async fn base_tip(&self, project: &str, base: &str) -> Result<String> {
        let s = self.services_for(project)?;
        let base = match base {
            "" => s.projects.get_project(project).await?.base_branch,
            b => b.to_owned(),
        };
        s.projects.branch_tip(project, &base).await
    }

    async fn new_box_id(&self, project: &str) -> Result<String> {
        use recur_engine::workspace::ids::{KITCHEN_ADJECTIVES, KITCHEN_DISHES, alloc_kitchen_id};
        let all = self.workspaces_list_workspaces().await?;
        let taken: std::collections::HashSet<String> = all
            .iter()
            .filter(|w| w.project_id == project)
            .filter_map(|w| Some(recur_git::split_workspace_id(&w.id)?.1))
            .collect();
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let (adj, dish) = (words(&KITCHEN_ADJECTIVES), words(&KITCHEN_DISHES));
        let kitchen = alloc_kitchen_id(&adj, &dish, |k| taken.contains(k));
        let own = recur_domain::bare_id(project);
        recur_domain::new_workspace_id(own, &kitchen).map_err(Error::from_display)
    }

    pub(super) async fn keep_token(&self, item: &str, value: &str) -> Result<()> {
        let (vault, item) = (Arc::clone(&self.opts.tokens), item.to_owned());
        let value = Some(value.to_owned()).filter(|v| !v.is_empty());
        {
            let mut secrets = self.boxes.secrets.lock();
            match &value {
                Some(v) => secrets.insert(item.clone(), v.clone()),
                None => secrets.remove(&item),
            };
        }
        tokio::task::spawn_blocking(move || vault.set(&item, value.as_deref()))
            .await
            .map_err(Error::from_display)?
            .map_err(Error::from_display)
    }

    // ---- the steps ----

    pub(super) async fn start_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        self.add_box_machine(id).await?;
        if !rec.moving_in {
            self.place_workspace(id, &rec.key(), 0).await?;
        }
        let cancel = match self.boxes.jobs.lock().get(id) {
            Some(j) => j.cancel.clone(),
            None => return Ok(()),
        };
        tokio::select! {
            () = cancel.cancelled() => return self.give_up(rec).await,
            made = self.make_box(rec) => made?,
        }
        let placed = tokio::select! {
            () = cancel.cancelled(), if !self.committed(rec) => {
                return self.give_up(rec).await;
            }
            p = self.deliver(rec) => p,
        };
        placed?;
        self.fault("sbx:delivered").await;
        let (d, _) = self.driver_of(&rec.provider)?;
        let ends = d.describe(&rec.name).await.ok().and_then(|s| s.expires);
        let write = self.boxes.write(id, |r| {
            r.phase = Phase::Up;
            r.delivered = true;
            // It is in the box now.
            r.start = None;
            r.ends = ends.map_or(r.ends, ms_of);
            r.unsaved = true;
            r.why.clear();
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// It has come too far to be called off, or thrown away: its workspace may be in it.
    pub(super) fn committed(&self, rec: &Record) -> bool {
        let now = self.boxes.record(&rec.workspace);
        now.is_some_and(|r| r.begun || r.delivered)
            || rec.moving_in && self.seats.owns(Some(&rec.key()), &rec.workspace)
    }

    /// Called off: what was made goes, and the workspace that was to move in stays.
    async fn give_up(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        if rec.moving_in {
            let _ = self.cancel_move(&rec.workspace).await;
        }
        self.drop_started(rec).await;
        self.boxes
            .write(&rec.workspace, |r| r.phase = Phase::Gone)
            .await?;
        Ok(())
    }

    /// The box, with a host that answers here.
    async fn make_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        let (d, provider) = self.driver_of(&rec.provider)?;
        self.in_time(rec, &*d, i64::MAX).await?;
        if !rec.name.is_empty() && rec.reached == rec.name {
            return self.reach_again(rec, &*d, &provider).await;
        }
        self.boxes.say(id, "Contacting provider");
        let account = Self::sorted(retrying(|| d.check()).await, &provider)?;
        let drivers = self.boxes.drivers.get();
        let drivers =
            drivers.ok_or_else(|| Stop::Off("Sandboxes aren't available in this Recur.".into()))?;
        let artifact = drivers.artifact(account.arch).await.map_err(Stop::Off)?;
        let token = self.secret(&rec.machine);
        let token = token.ok_or_else(|| Stop::Off("Its token is missing.".into()))?;
        let who = Identity {
            machine: rec.machine.clone(),
            token: Secret::new(token),
        };
        let snapshot = self.prepared(&rec.provider, &rec.project, &artifact.version, &rec.profile);
        let caps = d.capabilities();
        let mut spec = self.spec(rec, &caps).await;
        let run = caps.max_run.map_or(spec.max_run, |m| m.min(spec.max_run));
        spec.max_run = run;
        self.counting(rec).await?;
        // From here on there may be a box.
        self.boxes.write(id, |r| r.asked = true).await?;
        self.fault("sbx:asked").await;
        let progress = {
            let (me, id) = (Arc::downgrade(self), id.to_owned());
            move |s: &str| {
                if let Some(me) = me.upgrade() {
                    me.boxes.say(&id, s);
                }
            }
        };
        let device = self.opts.device_name.as_str();
        // Also for a box of another image: Docker's gate runs Recur's own.
        progress("Preparing image");
        let source = Self::sorted(retrying(|| d.source(&artifact)).await, &provider)?;
        let mut made = None;
        if let Some(s) = snapshot {
            let from = provision::from_snapshot(&spec, &s);
            let m = provision::create(&*d, &from, &artifact, &who, device, &progress).await;
            match m {
                Err(driver::Error::Gone(_) | driver::Error::NotFound(_)) => {
                    self.drop_prepared(&rec.provider, &rec.project).await?;
                }
                m => made = Some(m),
            }
        }
        let made = match made {
            Some(m) => m,
            None => {
                let image = self.boxes.provider(&rec.provider).unwrap_or_default().image;
                spec.source = match image.trim() {
                    "" => source,
                    image => Source::Image(image.to_owned()),
                };
                provision::create(&*d, &spec, &artifact, &who, device, &progress).await
            }
        };
        let runner = Self::sorted(made, &provider)?;
        self.fault("sbx:created").await;
        self.boxes.say(id, "Connecting");
        self.open_box(rec, &runner.address)?;
        self.box_connects(rec, 60).await?;
        // What runs in it from here on may be anybody's.
        let name = rec.name.clone();
        self.boxes.write(id, |r| r.reached = name).await?;
        self.set_box_up(rec).await
    }

    /// A box that has its host and its keys. Waking it may replace an older host, always behind
    /// its rule: the network is never opened for a box that holds a person's things.
    async fn reach_again(
        self: &Arc<Self>,
        rec: &Record,
        d: &dyn Driver,
        provider: &str,
    ) -> Stepped<()> {
        let id = rec.workspace.as_str();
        self.boxes.say(id, "Connecting");
        self.counting(rec).await?;
        let artifact = self.box_artifact(rec, d).await;
        let run = self.run_time(rec);
        let woken = provision::wake(d, &rec.name, run, artifact.as_ref()).await;
        let dial = match woken {
            Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {
                self.boxes.write(id, |r| r.reached.clear()).await?;
                let why = format!("{provider} no longer has this sandbox.");
                return Err(match self.committed(rec) {
                    true => Stop::Off(why),
                    false => Stop::Again(why),
                });
            }
            woken => Self::sorted(woken, provider)?,
        };
        self.open_box(rec, &dial.address)?;
        self.box_connects(rec, 60).await?;
        self.set_box_up(rec).await
    }

    async fn spec(&self, rec: &Record, caps: &driver::Capabilities) -> Spec {
        let p = &rec.profile;
        let at = self.boxes.provider(&rec.provider).unwrap_or_default();
        let network = Network {
            access: match p.network {
                SandboxNetwork::Open => Access::Open,
                SandboxNetwork::Only => Access::Only(p.domains.clone()),
                SandboxNetwork::Default => {
                    let all = DEFAULT_DOMAINS.iter().map(|d| (*d).to_owned());
                    Access::Only(all.chain(p.domains.iter().cloned()).collect())
                }
            },
        };
        let mut files = vec![provision::env_file()];
        files.extend(self.stand_ins(rec).await);
        let mut vars = Vec::new();
        if caps.stops_when_done {
            let idle = (p.idle_min * self.boxes.pace().minute / 1000).max(5);
            vars.push(("RECUR_SANDBOX_IDLE".to_owned(), idle.to_string()));
        }
        Spec {
            name: rec.name.clone(),
            source: Source::Default,
            size: Size {
                cpus: p.cpus.clamp(1, 32) as u32,
                memory_mb: p.memory_mb.clamp(512, 64 << 10) as u32,
            },
            vm: at.vm,
            max_run: self.run_time(rec),
            region: Some(at.region).filter(|r| !r.is_empty()),
            network,
            env: vars,
            files,
            labels: vec![("workspace".into(), rec.workspace.clone())],
        }
    }

    /// What its native CLIs sign in with: stand-ins of this machine's logins, which have no
    /// secret in them, and the certificate of the model proxy that swaps them; and git's name,
    /// email and signers, which sign here.
    async fn stand_ins(&self, rec: &Record) -> Vec<File> {
        let file = |path: String, content: &str, mode| File {
            path,
            content: content.as_bytes().to_vec(),
            mode,
        };
        let lend = lends_github(&rec.profile);
        let repo = self.local_checkout(&rec.project).await;
        let config = git_signing::box_gitconfig(repo.as_deref()).await;
        let mut files = vec![
            file(".gitconfig".into(), &config, 0o644),
            file(
                format!(".recur-bin/{}", git_signing::SSH_SIGNER_NAME),
                git_signing::SSH_SIGNER,
                0o755,
            ),
            file(
                format!(".recur-bin/{}", git_signing::GPG_SIGNER_NAME),
                git_signing::GPG_SIGNER,
                0o755,
            ),
        ];
        if let Some(p) = self.boxes.model.get() {
            files.push(File {
                path: provision::MODEL_CA.into(),
                content: p.ca_pem().as_bytes().to_vec(),
                mode: 0o644,
            });
        }
        let logins = self.boxes.agents.get().map(|e| proxy_logins(e, lend));
        for l in logins.unwrap_or_default() {
            match l.stand_ins().await {
                Ok(s) => files.extend(s.into_iter().map(|s| File {
                    path: s.path,
                    content: s.content,
                    mode: 0o600,
                })),
                Err(e) => tracing::info!("sandboxes: no stand-in for {}: {e}", l.provider()),
            }
        }
        files
    }

    /// This machine's checkout of a project, when it has one.
    async fn local_checkout(&self, project: &str) -> Option<String> {
        let places = self.project_places(project);
        let (_, here) = places.into_iter().find(|(p, _)| p.is_none())?;
        let p = self.local.projects.get_project(&here).await.ok()?;
        Some(p.repo_path).filter(|r| !r.is_empty())
    }

    /// What its host is told: models as here, and whether agents ask. Its agents are signed in
    /// with stand-ins of this machine's logins, as of now: files in its home, and settings that
    /// name this machine's compatible endpoints with stand-ins for their keys.
    async fn set_box_up(&self, rec: &Record) -> Stepped<()> {
        self.boxes.say(&rec.workspace, "Setting up");
        let files = self.stand_ins(rec).await;
        if !files.is_empty() {
            let (d, provider) = self.driver_of(&rec.provider)?;
            Self::sorted(retrying(|| d.put(&rec.name, &files)).await, &provider)?;
        }
        let s = self.of(&rec.key())?;
        let mine = self.local.settings.get_settings().await?;
        let mut set = s.settings.get_settings().await?;
        carry_settings(&mine, &mut set);
        set.bypass_permissions = !rec.profile.ask;
        set.compatible_providers = mine.compatible_providers.clone();
        for p in &mut set.compatible_providers {
            p.api_key.clear();
            p.extra_headers.clear();
        }
        let lend = lends_github(&rec.profile);
        let logins = self.boxes.agents.get().map(|e| proxy_logins(e, lend));
        for l in logins.unwrap_or_default() {
            l.sign_in(&mut set);
        }
        debug_assert!(set.linear_api_key.is_empty() || set.linear_api_key == REDACTED);
        s.settings.set_settings(&set).await?;
        self.carry_project(rec).await;
        Ok(())
    }

    /// Its copy of the project opens and lands pull requests as the project here says, once it
    /// has one. Best effort: a box wakes without its project's home.
    async fn carry_project(&self, rec: &Record) {
        let key = rec.key();
        let places = self.project_places(&rec.project);
        let Some((_, there_id)) = places
            .into_iter()
            .find(|(p, _)| p.as_deref() == Some(&*key))
        else {
            return;
        };
        let carried: Result<()> = async {
            let mine = self.services_for(&rec.project)?;
            let mine = mine.projects.get_project(&rec.project).await?;
            let there = self.of(&key)?;
            let mut theirs = there.projects.get_project(&there_id).await?;
            let before = theirs.clone();
            carry_project(&mine, &mut theirs);
            if theirs != before {
                there.projects.update_project_run_config(&theirs).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = carried {
            tracing::info!(
                "sandbox {}: project settings not carried: {e}",
                rec.workspace
            );
        }
    }

    /// The project, the code and the first message, or the workspace itself.
    async fn deliver(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        let key = rec.key();
        if rec.moving_in {
            self.move_into(rec).await?;
            self.carry_project(rec).await;
            return Ok(());
        }
        let Some(start) = rec.start.clone() else {
            return Ok(());
        };
        self.boxes.say(id, "Setting up project");
        let project = self.ensure_project(&key, &rec.project).await?;
        self.carry_project(rec).await;
        self.fault("sbx:project").await;
        let base = match start.base_branch.trim() {
            "" => {
                let from = self.services_for(&rec.project)?;
                let p = from.projects.get_project(&rec.project).await?;
                p.base_branch
            }
            b => b.to_owned(),
        };
        self.send_base(&rec.project, &key, &project, &base, &rec.base_tip)
            .await?;
        self.fault("sbx:code").await;
        self.boxes.say(id, "Starting workspace");
        let there = self.of(&key)?;
        let start = WorkspaceStart {
            project_id: project,
            base_branch: base,
            ..start
        };
        self.boxes.write(id, |r| r.begun = true).await?;
        there.workspaces.begin_workspace(&start).await?;
        self.fault("sbx:begun").await;
        if let Some(r) = self.remote(&key) {
            let list = r.fetch(&there, Lists::WORKSPACES);
            let _ = tokio::time::timeout(Duration::from_secs(60), list).await;
            r.announce(true, false);
        }
        Ok(())
    }

    /// Has the base branch at a machine be where it is here.
    pub(in crate::router) async fn send_base(
        &self,
        project: &str,
        to: &str,
        project_there: &str,
        base: &str,
        tip: &str,
    ) -> Result<()> {
        let (from, there) = (self.services_for(project)?, self.of(to)?);
        let put = there.projects.put_branch(project_there, base, tip, &None);
        let have = put.await?;
        if have.is_empty() {
            return Ok(());
        }
        let bundle = from.projects.bundle_branch(project, base, &have);
        let part = bundle.await?;
        self.carry_part(&from, &there, &part, &|_| {}).await?;
        let part = Some(part);
        let put = there.projects.put_branch(project_there, base, tip, &part);
        match put.await?.is_empty() {
            true => Ok(()),
            false => Err(Error::new(format!("couldn't transfer branch {base}"))),
        }
    }

    async fn move_into(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let (id, key) = (rec.workspace.as_str(), rec.key());
        let mut changed = self.managed_watch();
        let mut begun = self.mover_has(id);
        loop {
            // That it let go is in this machine's own list.
            let _ = self.local_workspaces().await;
            if self.seats.owns(Some(&key), id) && !self.is_moving(id) {
                return Ok(());
            }
            match self.move_shown(id) {
                Some(m) if m.step == MoveStep::Failed && begun => {
                    let _ = self.cancel_move(id).await;
                    return Err(Stop::Off(m.error));
                }
                Some(m) if !m.over() => {
                    begun = true;
                    let now = match m.waits.is_empty() {
                        true => m.now,
                        false => format!("Waiting for {}", m.waits),
                    };
                    self.boxes.say(id, now);
                }
                _ => {
                    let moved = Arc::clone(self).start_move(id.to_owned(), key.clone(), rec.stop);
                    moved.await?;
                    begun = true;
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), changed.changed()).await;
        }
    }

    /// Makes a deleted box again, from the newest saves of what was in it.
    pub(super) async fn make_again(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let id = rec.workspace.as_str();
        self.boxes.say(id, "Restoring from backup");
        let who = Identity::new();
        // The token of one it moves out of is kept: it stays in that one when this fails.
        if !rec.asked && rec.leaving.is_none() {
            // The old box's token opens nothing any more.
            self.keep_token(&rec.machine, who.token.expose()).await?;
        }
        self.add_box_machine(id).await?;
        self.make_box(rec).await?;
        let key = rec.key();
        // Those that went on elsewhere meanwhile are there.
        for w in &self.owned(rec) {
            if !self.saver.keeps(w) {
                continue;
            }
            let known = self.seats.record(w).map_or(0, |r| r.generation);
            let newest = self.saver.store()?.newest(w).map_err(Error::from_display)?;
            let saved = newest.map_or(0, |s| s.manifest.generation);
            let say = |now: String| self.boxes.say(id, now);
            // The save's own owner was this very box, as it was made before.
            let generation = known.max(saved) + 1;
            let made = self.restore_workspace(w, &key, generation, &say).await;
            let (_, generation) = made?;
            self.fault("sbx:restored").await;
            self.place_workspace(w, &key, generation).await?;
            self.saver.moved(w, &key).await;
        }
        let (d, _) = self.driver_of(&rec.provider)?;
        let ends = d.describe(&rec.name).await.ok().and_then(|s| s.expires);
        let write = self.boxes.write(id, |r| {
            up_or_back_to_sleep(r);
            r.restoring = false;
            r.ends = ends.map_or(r.ends, ms_of);
            (r.finished, r.collected, r.unsaved) = (false, false, true);
        });
        write.await?;
        self.boxes.say(id, "");
        Ok(())
    }

    /// Its workspace goes into a new box of another provider or profile: this one goes to sleep
    /// with a save, which the new one is made from as a deleted one is.
    async fn move_box(
        &self,
        rec: Record,
        provider: String,
        profile: SandboxProfile,
        stop: bool,
    ) -> Result<String> {
        let id = rec.workspace.clone();
        if rec.provider == provider && rec.profile.id == profile.id {
            return Err(Error::new("The workspace is already there."));
        }
        if self.is_moving(&id) || rec.move_to.is_some() || rec.leaving.is_some() {
            return Err(Error::new("The workspace is already being moved."));
        }
        let to = Moved {
            provider,
            profile,
            ..Moved::default()
        };
        let mut can = false;
        let write = self.boxes.write(&id, |r| {
            can = matches!(r.phase, Phase::Up | Phase::Asleep | Phase::Deleted);
            if can {
                r.move_to = Some(to);
                r.why.clear();
            }
            if r.phase == Phase::Up {
                (r.phase, r.stop) = (Phase::Sleeping, stop);
            }
        });
        write.await?;
        if !can {
            return Err(Error::new("Sandbox is busy. Try again in a moment."));
        }
        self.boxes.nudge(&id);
        Ok(id)
    }

    /// It sleeps with its save: the new box is made from that.
    pub(super) async fn into_new_box(self: &Arc<Self>, rec: &Record) -> Stepped<()> {
        let Some(to) = rec.move_to.clone() else {
            return Ok(());
        };
        let stays = match self.boxes.at_limit(&rec.workspace) {
            _ if rec.unsaved || !self.stored(rec) => {
                Some("its latest state isn't backed up. Wake it, then move it.".to_owned())
            }
            why => why,
        };
        if let Some(why) = stays {
            let write = self.boxes.advance(rec, |r| {
                r.move_to = None;
                r.why = format!("Stayed in its current sandbox: {why}");
            });
            write.await?;
            return Ok(());
        }
        let from = Moved {
            provider: rec.provider.clone(),
            profile: rec.profile.clone(),
            name: rec.name.clone(),
            reached: rec.reached.clone(),
        };
        let write = self.boxes.advance(rec, |r| {
            (r.provider, r.profile) = (to.provider, to.profile);
            (r.name, r.reached, r.asked) = (box_name(), String::new(), false);
            (r.phase, r.restoring, r.began) = (Phase::Waking, true, now_ms());
            (r.leaving, r.move_to) = (Some(from), None);
            r.why.clear();
        });
        write.await?;
        Ok(())
    }

    /// The box it moved out of goes, now that the new one has its workspace.
    pub(super) async fn end_old_box(&self, rec: &Record) -> Stepped<()> {
        let Some(old) = &rec.leaving else {
            return Ok(());
        };
        if !old.name.is_empty()
            && let Ok((d, provider)) = self.driver_of(&old.provider)
        {
            match retrying(|| d.delete(&old.name)).await {
                Ok(()) | Err(driver::Error::NotFound(_) | driver::Error::Gone(_)) => {}
                Err(e) if e.retry(0).is_some() => return Self::sorted(Err(e), &provider),
                // simplify: one that cannot be deleted is left over, as one nobody has a record of.
                Err(e) => tracing::info!("sandbox {}: {e}", old.name),
            }
        }
        self.boxes.advance(rec, |r| r.leaving = None).await?;
        Ok(())
    }

    /// The new box did not come to be: the workspace stays in the old one, asleep, or deleted
    /// with its save.
    pub(super) async fn stay_in_old_box(&self, rec: &Record, why: &str) -> Result<()> {
        let Some(old) = rec.leaving.clone() else {
            return Ok(());
        };
        let write = self.boxes.write(&rec.workspace, |r| {
            r.phase = match old.name.is_empty() {
                true => Phase::Deleted,
                false => Phase::Asleep,
            };
            r.asked = !old.name.is_empty();
            (r.provider, r.profile) = (old.provider, old.profile);
            (r.name, r.reached) = (old.name, old.reached);
            (r.leaving, r.restoring) = (None, false);
            r.why = format!("Stayed in its current sandbox: {why}");
        });
        write.await.map(drop)
    }
}

/// What of this machine's settings a sandbox works with: no secret, path or command.
pub(in crate::router) fn carry_settings(from: &Settings, to: &mut Settings) {
    macro_rules! carry {
        ($($field:ident),* $(,)?) => {$( to.$field = from.$field.clone(); )*};
    }
    carry!(
        model_ask,
        model_plan,
        model_agent,
        model_review,
        model_loop,
        model_workspace_title,
        flags_ask,
        flags_plan,
        flags_agent,
        flags_review,
        flags_loop,
        flags_workspace_title,
        child_workspace_model,
        default_merge_method,
        default_update_base_method,
        default_squash_commit_message,
        default_merge_commit_message,
        conventional_commits,
        branch_name_prefix,
        branch_prefix_mode,
        branch_prefix_custom,
    );
}

/// What of a project says how its pull requests open and land.
fn carry_project(from: &Project, to: &mut Project) {
    to.pr_on_github = from.pr_on_github;
    to.merge_method = from.merge_method.clone();
    to.update_base_method = from.update_base_method.clone();
    to.update_base_before_review = from.update_base_before_review;
    to.squash_commit_message = from.squash_commit_message.clone();
    to.merge_commit_message = from.merge_commit_message.clone();
}

fn start_title(s: &WorkspaceStart) -> String {
    let peeled = recur_engine::chat::surface::peel_chat_surface(&s.text).map(|(t, _)| t);
    let text = [&s.name, &s.display, peeled.as_ref().unwrap_or(&s.text)];
    let text = text.into_iter().find(|t| !t.trim().is_empty());
    let line = text.and_then(|t| t.trim().lines().next());
    let line: String = line.unwrap_or_default().chars().take(48).collect();
    match line.is_empty() {
        true => "New Workspace".into(),
        false => line,
    }
}

/// The row until its sandbox lists it.
fn new_row(id: &str, s: &WorkspaceStart, title: &str) -> Workspace {
    Workspace {
        id: id.to_owned(),
        r#type: recur_domain::WORKSPACE_SOLO.into(),
        group: recur_domain::Group::Active,
        goal: title.to_owned(),
        short: title.to_owned(),
        status_label: "Creating".into(),
        phase: "creating".into(),
        last: "creating".into(),
        base_branch: s.base_branch.clone(),
        elapsed_label: "just now".into(),
        created_at: now_ms(),
        ..Workspace::default()
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    #[test]
    fn a_title_leaves_out_the_surface_marker() {
        let start = WorkspaceStart {
            text:
                "⟦recur-surface⟧{\"surface\":\"workspace\"}⟦/recur-surface⟧\nCLI chess game in Go"
                    .into(),
            ..WorkspaceStart::default()
        };
        assert_eq!(start_title(&start), "CLI chess game in Go");
    }
}
