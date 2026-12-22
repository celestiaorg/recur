//! Projects that start ready at a provider, and the check of what a driver assumes.

use super::life::{PREPARE, Stop};
use super::*;

use recur_runners::driver::{Size, Source, Spec, retrying};
use recur_runners::provision;
use recur_runners::vercel::live;

/// A bundle on its way through this process.
const MAX_BUNDLE: i64 = 4 << 30;

impl Router {
    /// The snapshot of a project at a provider, when its host is `version`, for a box of
    /// `profile`'s size.
    pub(super) fn prepared(
        &self,
        provider: &str,
        project: &str,
        version: &str,
        profile: &SandboxProfile,
    ) -> Option<String> {
        let c = self.boxes.config.lock();
        let kind = c.providers.iter().find(|x| x.id == provider)?.kind;
        let p = c.prepared.iter();
        let p = p.filter(|p| p.provider == provider && p.project == project);
        let p = p.into_iter().find(|p| p.version == version)?;
        // simplify: an E2B or InstaBox snapshot keeps the size it was made at, so only a profile
        // of that size starts ready there. One snapshot per size would lift that.
        let sized = (p.cpus, p.memory_mb) == (profile.cpus, profile.memory_mb);
        if matches!(kind, SandboxKind::E2b | SandboxKind::Instabox) && !sized {
            return None;
        }
        Some(p.snapshot.clone()).filter(|s| !s.is_empty())
    }

    pub(super) fn shown_prepared(&self, c: &Config) -> Vec<SandboxPrepared> {
        let now = self.boxes.preparing.lock().clone();
        let mut out: Vec<SandboxPrepared> = c
            .prepared
            .iter()
            .filter(|p| !p.snapshot.is_empty())
            .map(|p| SandboxPrepared {
                provider: p.provider.clone(),
                project_id: p.project.clone(),
                at: p.at,
                behind: false,
                ..SandboxPrepared::default()
            })
            .collect();
        for ((provider, project), p) in now {
            let at = out
                .iter_mut()
                .find(|o| o.provider == provider && o.project_id == project);
            match at {
                Some(o) => (o.now, o.error, o.behind) = (p.now, p.error, p.behind),
                None => out.push(p),
            }
        }
        out.retain(|p| p.at != 0 || !p.now.is_empty() || !p.error.is_empty());
        out
    }

    fn say_preparing(&self, provider: &str, project: &str, f: impl FnOnce(&mut SandboxPrepared)) {
        {
            let mut all = self.boxes.preparing.lock();
            let key = (provider.to_owned(), project.to_owned());
            let p = all.entry(key).or_insert_with(|| SandboxPrepared {
                provider: provider.to_owned(),
                project_id: project.to_owned(),
                ..SandboxPrepared::default()
            });
            f(p);
        }
        self.publish_sandboxes();
    }

    pub(super) async fn begin_preparing(
        self: Arc<Self>,
        provider: String,
        project: String,
    ) -> Result<()> {
        {
            let _one = self.boxes.starting.lock().await;
            let key = (provider.clone(), project.clone());
            let mine = self.boxes.preparing.lock().get(&key).cloned();
            if mine.is_some_and(|p| !p.now.is_empty()) {
                return Ok(());
            }
            if let Some(why) = self.boxes.at_limit("") {
                return Err(Error::new(why));
            }
            self.say_preparing(&provider, &project, |p| {
                p.now = "Beginning".into();
                p.error.clear();
            });
        }
        let me = Arc::clone(&self);
        self.handle.spawn(async move {
            let done = me.prepare_project(&provider, &project).await;
            let error = match done {
                Ok(()) => String::new(),
                Err(Stop::Again(e) | Stop::Off(e)) => e,
            };
            me.say_preparing(&provider, &project, |p| {
                p.now.clear();
                p.error = error;
                p.behind = false;
            });
        });
        Ok(())
    }

    async fn prepare_project(
        self: &Arc<Self>,
        provider_id: &str,
        project: &str,
    ) -> std::result::Result<(), Stop> {
        let (found, profiles) = {
            let c = self.boxes.config.lock();
            let p = c.providers.iter().find(|p| p.id == provider_id).cloned();
            (p, c.profiles.clone())
        };
        let found = found.ok_or_else(|| Stop::Off("That provider was removed.".into()))?;
        let (d, provider) = self.driver_of(provider_id)?;
        let caps = d.capabilities();
        if !caps.snapshots {
            return Err(Stop::Off(format!("{provider} doesn't support snapshots.")));
        }
        let account = Self::sorted(retrying(|| d.check()).await, &provider)?;
        let drivers = self.boxes.drivers.get();
        let drivers =
            drivers.ok_or_else(|| Stop::Off("Sandboxes aren't available in this Recur.".into()))?;
        let artifact = drivers.artifact(account.arch).await.map_err(Stop::Off)?;
        let from = self.services_for(project)?;
        let install = from.projects.export_project(project).await?;
        let p = from.projects.get_project(project).await?;
        let tip = from.projects.branch_tip(project, &p.base_branch).await?;
        self.say_preparing(provider_id, project, |p| p.now = "Reading project".into());
        let dir = tempfile::tempdir().map_err(Error::from_display)?;
        let bundle = dir.path().join("bundle");
        self.fetch_bundle(&from, project, &bundle).await?;
        let name = format!("{PREPARE}{}", random_hex(5));
        self.note_preparing(provider_id, project, |x| x.making = name.clone())
            .await?;
        self.fault("sbx:preparing").await;
        let branch = p.base_branch.strip_prefix("origin/");
        let branch = branch.unwrap_or(&p.base_branch);
        let folder: String = p
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let work = provision::Project {
            folder: folder.trim_matches('-'),
            bundle: &bundle,
            branch,
            remote: &install.remote,
            setup: &p.setup_cmd,
        };
        let source = Self::sorted(retrying(|| d.source(&artifact)).await, &provider)?;
        let size = SandboxProfile::default();
        let spec = Spec {
            name,
            source: match found.image.trim() {
                "" => source,
                image => Source::Image(image.to_owned()),
            },
            size: Size {
                cpus: size.cpus as u32,
                memory_mb: size.memory_mb as u32,
            },
            vm: found.vm,
            max_run: Duration::from_secs(1800),
            region: Some(found.region.clone()).filter(|r| !r.is_empty()),
            network: prepare_network(&profiles),
            // Never a key, and no variable of a profile's.
            env: Vec::new(),
            files: Vec::new(),
            labels: Vec::new(),
        };
        let progress = {
            let (me, provider, project) = (
                Arc::downgrade(self),
                provider_id.to_owned(),
                project.to_owned(),
            );
            move |s: &str| {
                if let Some(me) = me.upgrade() {
                    me.say_preparing(&provider, &project, |p| s.clone_into(&mut p.now));
                }
            }
        };
        let began = now_ms();
        let made = provision::prepare(&*d, &spec, &artifact, Some(&work), &progress).await;
        let took = now_ms() - began;
        {
            let mut c = self.boxes.config.lock();
            *c.used.entry(month(began)).or_default() += took;
        }
        let snapshot = match made {
            Ok(s) => s,
            Err(e) => {
                self.note_preparing(provider_id, project, |x| x.making.clear())
                    .await?;
                return Self::sorted(Err(e), &provider);
            }
        };
        let kept = {
            let c = self.boxes.config.lock();
            c.providers.iter().any(|p| p.id == provider_id)
        };
        if !kept {
            let gone = retrying(|| d.delete_snapshot(&snapshot)).await;
            Self::sorted(gone, &provider)?;
            return Err(Stop::Off("That provider was removed.".into()));
        }
        let old = {
            let c = self.boxes.config.lock();
            let old = c.prepared.iter();
            let old = old.filter(|x| x.provider == provider_id && x.project == project);
            old.into_iter().map(|x| x.snapshot.clone()).next()
        };
        self.note_preparing(provider_id, project, |x| {
            x.making.clear();
            x.snapshot = snapshot;
            x.version.clone_from(&artifact.version);
            x.tip = tip;
            x.at = now_ms();
            (x.cpus, x.memory_mb) = (size.cpus, size.memory_mb);
        })
        .await?;
        if let Some(old) = old.filter(|o| !o.is_empty()) {
            let _ = retrying(|| d.delete_snapshot(&old)).await;
        }
        Ok(())
    }

    async fn note_preparing(
        &self,
        provider: &str,
        project: &str,
        f: impl FnOnce(&mut Prepared),
    ) -> Result<()> {
        {
            let mut c = self.boxes.config.lock();
            let at = c
                .prepared
                .iter()
                .position(|x| x.provider == provider && x.project == project);
            let at = at.unwrap_or_else(|| {
                c.prepared.push(Prepared {
                    provider: provider.to_owned(),
                    project: project.to_owned(),
                    ..Prepared::default()
                });
                c.prepared.len() - 1
            });
            f(&mut c.prepared[at]);
            c.prepared
                .retain(|x| !x.snapshot.is_empty() || !x.making.is_empty());
        }
        self.boxes.save_config().await
    }

    /// What cannot be deleted at its provider stays on record: nothing else knows of it.
    pub(super) async fn drop_prepared(&self, provider: &str, project: &str) -> Result<()> {
        let is = |x: &Prepared| x.provider == provider && x.project == project;
        let gone = {
            let c = self.boxes.config.lock();
            let gone = c.prepared.iter().find(|x| is(x) && !x.snapshot.is_empty());
            gone.cloned()
        };
        if let Some(g) = gone {
            let (d, name) = self.driver_of(provider)?;
            let deleted = retrying(|| d.delete_snapshot(&g.snapshot)).await;
            Self::sorted(deleted, &name)?;
        }
        self.boxes
            .preparing
            .lock()
            .remove(&(provider.to_owned(), project.to_owned()));
        self.boxes.config.lock().prepared.retain(|x| !is(x));
        self.boxes.save_config().await?;
        self.publish_sandboxes();
        Ok(())
    }

    /// Projects whose base moved since they were made ready are made ready again.
    pub(super) async fn refresh_prepared(self: &Arc<Self>) {
        let all = self.boxes.config.lock().prepared.clone();
        for p in all {
            let Ok(from) = self.services_for(&p.project) else {
                continue;
            };
            let Ok(project) = from.projects.get_project(&p.project).await else {
                continue;
            };
            let tip = from
                .projects
                .branch_tip(&p.project, &project.base_branch)
                .await;
            if tip.is_ok_and(|t| t != p.tip) && !p.snapshot.is_empty() {
                let (provider, project) = (p.provider.clone(), p.project.clone());
                self.say_preparing(&provider, &project, |x| x.behind = true);
                if let Err(e) = Arc::clone(self).begin_preparing(provider, project).await {
                    tracing::info!("sandboxes: {e}");
                }
            }
        }
    }

    async fn fetch_bundle(&self, from: &Services, project: &str, to: &Path) -> Result<()> {
        use base64::Engine as _;
        use std::io::Write as _;
        let part = from.projects.bundle_project(project).await?;
        if part.size > MAX_BUNDLE {
            return Err(Error::new(
                "the project is too large for a Start ready snapshot",
            ));
        }
        let mut file = std::fs::File::create(to).map_err(Error::from_display)?;
        let mut at = 0;
        while at < part.size {
            let piece = from.projects.read_project_bundle(&part.sha256, at).await?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(piece);
            let bytes = bytes.map_err(Error::from_display)?;
            if bytes.is_empty() {
                return Err(Error::new("the project bundle is missing"));
            }
            file.write_all(&bytes).map_err(Error::from_display)?;
            at += bytes.len() as i64;
        }
        Ok(())
    }

    // ---- the live check ----

    pub(super) async fn begin_trying(self: Arc<Self>, id: String) -> Result<()> {
        let p = self.boxes.provider(&id);
        let p = p.ok_or_else(|| Error::new("That provider was removed."))?;
        if p.kind == SandboxKind::Docker {
            return Err(Error::new("Run a test isn't available for Docker."));
        }
        {
            let mut live = self.boxes.live.lock();
            if live.get(&id).is_some_and(|l| l.running) {
                return Ok(());
            }
            let fresh = SandboxLive {
                running: true,
                lines: Vec::new(),
            };
            live.insert(id.clone(), fresh);
        }
        self.publish_sandboxes();
        let key = self.secret(&super::life::provider_item(&id));
        let manager = self.opts.machine_id.clone().unwrap_or_default();
        let me = Arc::clone(&self);
        self.handle.spawn(async move {
            let said = {
                let (me, id) = (Arc::downgrade(&me), id.clone());
                move |f: live::Finding| {
                    let Some(me) = me.upgrade() else { return };
                    if let Some(l) = me.boxes.live.lock().get_mut(&id) {
                        l.lines.push(recur_services::api::SandboxLine {
                            what: f.what,
                            as_assumed: f.as_assumed,
                            found: f.found,
                        });
                    }
                    me.publish_sandboxes();
                }
            };
            let key = Secret::new(key.unwrap_or_default());
            let failed = match p.kind {
                SandboxKind::Sprites => match Sprites::new(key, &manager) {
                    Ok(s) => {
                        recur_runners::sprites::live::check(&s, &said).await;
                        None
                    }
                    Err(e) => Some(e),
                },
                SandboxKind::E2b => match E2b::new(key, &p.server, &manager) {
                    Ok(e) => {
                        recur_runners::e2b::live::check(&e, &said).await;
                        None
                    }
                    Err(e) => Some(e),
                },
                _ => match Vercel::new(key, &p.team, &p.project, &manager) {
                    Ok(v) => {
                        live::check(&v, &said).await;
                        None
                    }
                    Err(e) => Some(e),
                },
            };
            if let Some(e) = failed {
                said(live::Finding {
                    what: "The account".into(),
                    as_assumed: Some(false),
                    found: e.to_string(),
                });
            }
            if let Some(l) = me.boxes.live.lock().get_mut(&id) {
                l.running = false;
            }
            me.publish_sandboxes();
        });
        Ok(())
    }
}

/// What a box without anything of a person's may reach while a project's setup runs in it: the
/// usual domains and those of every profile, since any of them may start from it.
fn prepare_network(profiles: &[SandboxProfile]) -> driver::Network {
    let all = driver::DEFAULT_DOMAINS.iter().map(|d| (*d).to_owned());
    let mut domains: Vec<String> = all
        .chain(profiles.iter().flat_map(|p| p.domains.iter().cloned()))
        .collect();
    domains.sort();
    domains.dedup();
    driver::Network {
        access: driver::Access::Only(domains),
    }
}
