//! One project on several machines is one row, and so are its pull requests: which rows those
//! are, what each is called, and the order this client keeps them in (`docs/places.md`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use recur_domain::{FILES_PROJECT_ID, Pr, PrSource, Project, ProjectGroup, Workspace, machine_of};
use recur_services::events::{MachinesChanged, PrUpdated};
use recur_services::{AppEvent, Result};
use serde::{Deserialize, Serialize};

use super::Router;
use super::remote::Remote;
use super::rows::{Lists, Rows, write_json};
use crate::place::{Names, Place, TwoWay};

/// What this machine has, and where the joined rows are.
#[derive(Default)]
pub(super) struct Joined {
    /// `None` before they are read: machines' rows keep the names they had.
    pub(super) projects: Option<Vec<(String, String)>>,
    prs: Vec<PrKey>,
    /// Every pull request's id by its project and number.
    numbers: HashMap<(String, i64), String>,
    /// The machine of a pull request's workspace, when its row is another's.
    holders: HashMap<String, Option<String>>,
    /// The machine whose a project is to set, of several others that have it.
    homes: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
struct PrKey {
    id: String,
    project: String,
    number: i64,
    workspace: String,
    branch: String,
    /// Opened by the account that reads it there.
    mine: bool,
}

impl PrKey {
    /// A pull request only one machine knows joins nothing.
    fn of(p: &Pr) -> Option<Self> {
        (p.source != PrSource::Local && p.number > 0).then(|| Self {
            id: p.id.clone(),
            project: p.project_id.clone(),
            number: p.number,
            workspace: p.workspace_id.clone(),
            branch: p.branch.clone(),
            mine: p.viewer_is_author(),
        })
    }
}

fn join_key(own_id: &str, p: &Project) -> String {
    match own_id {
        FILES_PROJECT_ID => FILES_PROJECT_ID.to_owned(),
        _ => p.join_key.clone(),
    }
}

/// The host's id of one of its rows.
fn own<'a>(place: &Place, id: &'a str, names: &TwoWay) -> std::borrow::Cow<'a, str> {
    match (names.own(id), machine_of(id)) {
        (Some(own), _) => own.to_owned().into(),
        (None, Some(key)) if key == place.key => recur_domain::bare_id(id).into(),
        _ => id.into(),
    }
}

impl Router {
    pub(super) async fn know_projects(&self, list: &[Project]) {
        let now: Vec<_> = list
            .iter()
            .map(|p| (p.id.clone(), join_key(&p.id, p)))
            .collect();
        let changed = {
            let mut j = self.joined.lock();
            let changed = j.projects.as_ref() != Some(&now);
            j.projects = Some(now);
            changed
        };
        if changed {
            self.rejoin_off_thread().await;
        }
    }

    pub(super) async fn know_prs(&self, list: &[Pr]) {
        let now: Vec<_> = list.iter().filter_map(PrKey::of).collect();
        let changed = {
            let mut j = self.joined.lock();
            let changed = j.prs != now;
            j.prs = now;
            changed
        };
        if changed {
            self.rejoin_off_thread().await;
        }
    }

    /// Views poll list calls on the UI thread.
    async fn rejoin_off_thread(&self) {
        if let Some(me) = self.me.upgrade()
            && !self.remotes().is_empty()
        {
            let _ = self.handle.spawn(async move { me.rejoin() }).await;
        }
    }

    /// Works out what every machine's projects and pull requests are called, and renames the
    /// rows of the machines where that changed.
    pub(super) fn rejoin(&self) {
        let _turn = self.joining.lock();
        let (projects, prs) = {
            let j = self.joined.lock();
            let Some(projects) = j.projects.clone() else {
                return;
            };
            (projects, j.prs.clone())
        };
        let mut remotes = self.remotes();
        // A sandbox's word for a project goes after every machine's.
        remotes.sort_by_key(|r| r.is_sandbox());
        let mut reps: HashMap<String, String> = HashMap::new();
        for (id, key) in projects.into_iter().filter(|(_, key)| !key.is_empty()) {
            reps.entry(key).or_insert(id);
        }
        let mut renames = Vec::new();
        for r in &remotes {
            let old = r.place.names();
            let mut names = TwoWay::default();
            let mut taken = HashSet::new();
            let mut renamed = BTreeMap::new();
            for p in &r.rows.lock().projects {
                let own = own(&r.place, &p.id, &old.projects);
                let alone = r.place.id(&own);
                let key = join_key(&own, p);
                // Two checkouts on one machine stay two.
                let shown = match key.is_empty() || !taken.insert(key.clone()) {
                    true => alone.clone(),
                    false => reps.entry(key).or_insert(alone.clone()).clone(),
                };
                if shown != p.id {
                    renamed.insert(p.id.clone(), shown.clone());
                }
                if shown != alone {
                    names.insert(own.into_owned(), shown);
                }
            }
            renames.push((old, names, renamed));
        }

        let mut numbers: HashMap<(String, i64), String> = HashMap::new();
        let mut held: HashMap<String, Option<String>> = HashMap::new();
        // Two sandboxes say it is theirs: it is neither's.
        let mut contested: HashSet<String> = HashSet::new();
        // Its branch, and whether the person opened it, as the row says it is.
        let mut said: HashMap<String, (String, bool)> = HashMap::new();
        for p in prs {
            if !p.workspace.is_empty() {
                held.entry(p.id.clone()).or_insert(None);
            }
            said.insert(p.id.clone(), (p.branch, p.mine));
            numbers.entry((p.project, p.number)).or_insert(p.id);
        }
        let theirs: Vec<Vec<(String, PrKey)>> = remotes
            .iter()
            .zip(&renames)
            .map(|(r, (old, _, renamed))| {
                let rows = r.rows.lock();
                let keys = rows.prs.iter().filter_map(PrKey::of);
                keys.map(|mut p| {
                    if let Some(shown) = renamed.get(&p.project) {
                        p.project = shown.clone();
                    }
                    (own(&r.place, &p.id, &old.prs).into_owned(), p)
                })
                .collect()
            })
            .collect();
        // A project's own machine names its pull requests, then whoever comes first.
        for at_home in [true, false] {
            for (r, keys) in remotes.iter().zip(&theirs) {
                for (own, p) in keys {
                    if !at_home || machine_of(&p.project) == Some(&*r.key) {
                        let key = (p.project.clone(), p.number);
                        let id = numbers.entry(key).or_insert_with(|| r.place.id(own));
                        let its = || (p.branch.clone(), p.mine);
                        said.entry(id.clone()).or_insert_with(its);
                    }
                }
            }
        }
        let mut pr_renames = Vec::new();
        for (r, keys) in remotes.iter().zip(&theirs) {
            let (mut names, mut renamed) = (TwoWay::default(), BTreeMap::new());
            for (own, p) in keys {
                let shown = &numbers[&(p.project.clone(), p.number)];
                // Its own, and of the branch that the row's own machine says the request is. A
                // sandbox can name any branch: what somebody else opened is none of its.
                let holds = !p.workspace.is_empty()
                    && self.place_of(&p.workspace).as_ref() == Some(&r.key)
                    && {
                        let rows = r.rows.lock();
                        let w = rows.workspaces.iter().find(|w| w.id == p.workspace);
                        let its = said.get(shown);
                        let its = its.filter(|(_, mine)| *mine || !r.is_sandbox());
                        w.is_some_and(|w| its.is_some_and(|(branch, _)| *branch == w.branch))
                    };
                if holds {
                    let holder = held.entry(shown.clone()).or_insert(Some(r.key.clone()));
                    let other = holder.as_ref().filter(|h| **h != r.key);
                    if r.is_sandbox() && other.is_some_and(|h| self.is_box(h)) {
                        contested.insert(shown.clone());
                    }
                    if machine_of(shown) == Some(&*r.key) {
                        *holder = Some(r.key.clone());
                    }
                }
                if *shown != p.id {
                    renamed.insert(p.id.clone(), shown.clone());
                }
                if *shown != r.place.id(own) {
                    names.insert(own.clone(), shown.clone());
                }
            }
            pr_renames.push((names, renamed));
        }
        {
            let mut j = self.joined.lock();
            j.numbers = numbers;
            held.retain(|id, at| machine_of(id) != at.as_deref() && !contested.contains(id));
            j.holders = held;
        }

        for ((r, (old, projects, project_renames)), (prs, pr_renames)) in
            remotes.iter().zip(renames).zip(pr_renames)
        {
            let names = Names { projects, prs };
            {
                let mut rows = r.rows.lock();
                if *old != names {
                    r.place.set_names(names.clone());
                    rows.names = names;
                }
                if project_renames.is_empty() && pr_renames.is_empty() {
                    continue;
                }
                rows.rename(&project_renames, &pr_renames);
            }
            // What is on its way was read with the old names.
            r.reload(Lists::ALL, None);
            r.announce(true, false);
        }
        self.find_homes(&remotes);
    }

    /// Of a project that only other machines have, who is trusted for its settings: the Manager,
    /// else the one that has most of its workspaces on record. Never a sandbox.
    fn find_homes(&self, remotes: &[Arc<Remote>]) {
        let mut homes: HashMap<String, (usize, String)> = HashMap::new();
        for r in remotes.iter().filter(|r| !r.is_sandbox()) {
            let rows = r.rows.lock();
            for p in rows.projects.iter().filter(|p| machine_of(&p.id).is_some()) {
                let its = |w: &&Workspace| {
                    w.project_id == p.id && self.place_of(&w.id).as_ref() == Some(&r.key)
                };
                let most = match r.saved.lock().manager {
                    true => usize::MAX,
                    false => rows.workspaces.iter().filter(its).count(),
                };
                let home = homes.entry(p.id.clone());
                let home = home.or_insert_with(|| (most, r.key.clone()));
                if most > home.0 {
                    *home = (most, r.key.clone());
                }
            }
        }
        let homes = homes.into_iter().map(|(id, (_, key))| (id, key)).collect();
        let changed = {
            let mut j = self.joined.lock();
            let changed = j.homes != homes;
            j.homes = homes;
            changed
        };
        if changed {
            self.publish(AppEvent::MachinesChanged(MachinesChanged {
                rows: true,
                ..Default::default()
            }));
        }
    }

    /// The machine a call about a project goes to; `None` is this one.
    pub(super) fn project_home(&self, id: &str) -> Option<String> {
        let rep = machine_of(id)?.to_owned();
        Some(self.joined.lock().homes.get(id).cloned().unwrap_or(rep))
    }

    /// The machine a call about a pull request goes to: that of its workspace while it can be
    /// reached, else that of its row.
    pub(super) fn pr_place(&self, id: &str) -> Option<String> {
        let holder = self.joined.lock().holders.get(id).cloned();
        match holder {
            None => machine_of(id).map(str::to_owned),
            Some(None) => None,
            Some(Some(key)) => match self.remote(&key) {
                Some(r) if r.connected() => Some(key),
                _ => machine_of(id).map(str::to_owned),
            },
        }
    }

    /// Whether the machine whose row a pull request is can be asked what it is.
    pub(super) fn pr_answers(&self, id: &str) -> bool {
        machine_of(id).is_none_or(|key| self.remote(key).is_some_and(|r| r.connected()))
    }

    /// The machine of a pull request's workspace, when that is not its row's own.
    pub(super) fn pr_holder(&self, id: &str) -> Option<String> {
        self.joined.lock().holders.get(id).cloned().flatten()
    }

    /// The places that have a project, and its id there. `None` is this machine.
    pub(super) fn project_places(&self, id: &str) -> Vec<(Option<String>, String)> {
        let here = {
            let j = self.joined.lock();
            j.projects.iter().flatten().any(|(p, _)| p == id)
        };
        let mut out: Vec<_> = here.then(|| (None, id.to_owned())).into_iter().collect();
        for r in self.remotes() {
            if r.rows.lock().projects.iter().any(|p| p.id == id) {
                let own = own(&r.place, id, &r.place.names().projects).into_owned();
                out.push((Some(r.key.clone()), own));
            }
        }
        out
    }

    /// This machine's rows and each machine's that are not already there by the same id. A row is
    /// its own machine's, with what is the workspace's from the machine that has that.
    pub(super) fn merge_prs(&self, local: Vec<Pr>) -> Vec<Pr> {
        let mut out = local;
        let mut at: HashMap<String, usize> = out
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.clone(), i))
            .collect();
        for r in self.remotes() {
            for p in r.read(Lists::PRS, |rows| rows.prs.clone()) {
                match at.get(&p.id) {
                    None => {
                        at.insert(p.id.clone(), out.len());
                        out.push(p);
                    }
                    Some(i) if machine_of(&p.id) == Some(&*r.key) => out[*i] = p,
                    Some(_) => {}
                }
            }
        }
        for p in &mut out {
            if let Some(theirs) = self.held_row(&p.id) {
                match self.pr_answers(&p.id) {
                    true => held_by(p, theirs),
                    false => *p = theirs,
                }
            }
        }
        out
    }

    /// A pull request as the machine of its workspace last listed it.
    pub(super) fn held_row(&self, id: &str) -> Option<Pr> {
        let r = self.remote(&self.pr_holder(id)?)?;
        let rows = r.rows.lock();
        rows.prs.iter().find(|p| p.id == id).cloned()
    }

    /// A pull request's event from `from` as the one row sees it, or `None` when the row is
    /// another machine's to change.
    pub(super) fn pr_event(&self, from: Option<&Place>, ev: AppEvent) -> Option<AppEvent> {
        let holder = |id: &str| self.joined.lock().holders.get(id).cloned();
        let key = from.map(|p| p.key.as_str());
        let at_home = |id: &str| machine_of(id) == key;
        Some(match ev {
            AppEvent::PrUpdated(mut e) => {
                let d = std::sync::Arc::make_mut(&mut e);
                if let (Some(project), Some(number), Some(source)) =
                    (&d.project_id, d.number, &d.source)
                    && *source != PrSource::Local
                {
                    let named = self.named_pr(from, &d.pr_id, project, number);
                    d.pr_id = named;
                }
                let holds = match holder(&d.pr_id) {
                    Some(h) => h.as_deref() == key,
                    None => at_home(&d.pr_id),
                };
                if !at_home(&d.pr_id) && self.pr_answers(&d.pr_id) {
                    // What the request is, its row's own machine says.
                    *d = PrUpdated {
                        pr_id: std::mem::take(&mut d.pr_id),
                        workspace_id: d.workspace_id.take(),
                        pending_comments: d.pending_comments.take(),
                        updating_base: d.updating_base.take(),
                        pending_only: d.pending_only,
                        ..PrUpdated::default()
                    };
                }
                if !holds {
                    (d.workspace_id, d.pending_comments, d.updating_base) = (None, None, None);
                }
                AppEvent::PrUpdated(e)
            }
            AppEvent::PrsSynced(mut e) => {
                if let Some(prs) = &mut e.prs {
                    let prs = std::sync::Arc::make_mut(prs);
                    for p in prs.iter_mut().filter(|p| p.source != PrSource::Local) {
                        p.id = self.named_pr(from, &p.id, &p.project_id, p.number);
                    }
                    prs.retain(|p| match self.pr_answers(&p.id) {
                        true => at_home(&p.id),
                        false => holder(&p.id).is_some_and(|h| h.as_deref() == key),
                    });
                    for p in prs {
                        if let Some(theirs) = self.held_row(&p.id) {
                            held_by(p, theirs);
                        }
                    }
                }
                AppEvent::PrsSynced(e)
            }
            AppEvent::PrRemoved(d) if !at_home(&d.pr_id) => return None,
            AppEvent::PrComment(d)
                if !at_home(&d.pr_id) && holder(&d.pr_id).is_none_or(|h| h.as_deref() != key) =>
            {
                return None;
            }
            ev => ev,
        })
    }

    /// The id of pull request `number` of `project`, which a machine (or this one) calls `id`.
    fn named_pr(&self, from: Option<&Place>, id: &str, project: &str, number: i64) -> String {
        let mut j = self.joined.lock();
        let key = (project.to_owned(), number);
        let Some(known) = j.numbers.get(&key).cloned() else {
            j.numbers.insert(key, id.to_owned());
            return id.to_owned();
        };
        if known == id {
            return known;
        }
        match from {
            Some(place) => {
                let mut names = (*place.names()).clone();
                let own = own(place, id, &names.prs).into_owned();
                names.prs.insert(own, known.clone());
                place.set_names(names);
                known
            }
            // It had another machine's name until this one had it.
            None => {
                j.prs.push(PrKey {
                    id: id.to_owned(),
                    project: project.to_owned(),
                    number,
                    workspace: String::new(),
                    branch: String::new(),
                    mine: false,
                });
                drop(j);
                if let Some(me) = self.me.upgrade() {
                    self.handle.spawn(async move { me.rejoin() });
                }
                id.to_owned()
            }
        }
    }
}

/// What of a pull request is its workspace's, in the row that says what the request is.
pub(super) fn held_by(p: &mut Pr, theirs: Pr) {
    p.workspace_id = theirs.workspace_id;
    p.pending_comments = theirs.pending_comments;
    p.updating_base = theirs.updating_base;
    p.conflict_files = theirs.conflict_files;
    p.verify = theirs.verify;
    p.impact = theirs.impact;
    p.summary = theirs.summary;
    p.focus = theirs.focus;
}

/// Where this client puts rows of other machines, whose own order and groups are not this one's
/// to change.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Arrangement {
    /// Projects and groups of every machine.
    order: Vec<String>,
    /// Groups of projects that their own machine does not have in it.
    groups: BTreeMap<String, String>,
}

impl Arrangement {
    fn sort<T>(&self, rows: &mut [T], id: impl Fn(&T) -> &str) {
        if self.order.is_empty() {
            return;
        }
        let at = |row: &T| self.order.iter().position(|o| o == id(row));
        rows.sort_by_key(|r| at(r).unwrap_or(usize::MAX));
    }
}

impl Router {
    fn arrangement_path(&self) -> std::path::PathBuf {
        self.opts.data_dir.join("arrangement.json")
    }

    pub(super) fn load_arrangement(&self) {
        if let Ok(bytes) = std::fs::read(self.arrangement_path()) {
            *self.arrangement.lock() = serde_json::from_slice(&bytes).unwrap_or_default();
        }
    }

    fn arrange(&self, f: impl FnOnce(&mut Arrangement)) -> Result<()> {
        let mut a = self.arrangement.lock();
        f(&mut a);
        write_json(&self.arrangement_path(), &*a).map_err(recur_services::Error::from_display)
    }

    /// The order of every machine's rows among each other; this machine keeps its own as well.
    pub(super) fn keep_order(&self, ids: &[String]) -> Result<()> {
        let alone = self.remotes().is_empty();
        if alone && self.arrangement.lock().order.is_empty() {
            return Ok(());
        }
        let new: HashSet<&String> = ids.iter().collect();
        self.arrange(|a| {
            a.order.retain(|o| !alone && !new.contains(o));
            if !alone {
                a.order.extend(ids.iter().cloned());
            }
        })
    }

    pub(super) fn keep_group(&self, project: &str, group: Option<&str>) -> Result<()> {
        if group.is_none() && !self.arrangement.lock().groups.contains_key(project) {
            return Ok(());
        }
        self.arrange(|a| {
            match group {
                Some(g) => a.groups.insert(project.to_owned(), g.to_owned()),
                None => a.groups.remove(project),
            };
        })
    }

    pub(super) fn arranged_group(&self, project: &str) -> Option<String> {
        self.arrangement.lock().groups.get(project).cloned()
    }

    pub(super) fn merge_projects(&self, local: Vec<Project>) -> Vec<Project> {
        let mut out = local;
        let mut seen: HashSet<String> = out.iter().map(|p| p.id.clone()).collect();
        for r in self.remotes() {
            let rows = r.read(Lists::PROJECTS, |rows| rows.projects.clone());
            for p in rows {
                if seen.insert(p.id.clone()) {
                    out.push(p);
                } else if self.project_home(&p.id).as_ref() == Some(&r.key)
                    && let Some(row) = out.iter_mut().find(|o| o.id == p.id)
                {
                    *row = p;
                }
            }
        }
        let a = self.arrangement.lock();
        for p in &mut out {
            if let Some(g) = a.groups.get(&p.id) {
                p.group_id.clone_from(g);
            }
        }
        a.sort(&mut out, |p| &p.id);
        out
    }

    /// This machine's groups and the ones other machines' rows are in.
    pub(super) fn merge_groups(&self, local: Vec<ProjectGroup>) -> Vec<ProjectGroup> {
        let mut out = local;
        let shown = self.merge_projects(Vec::new());
        let alone = shown.iter().filter(|p| machine_of(&p.id).is_some());
        let mut used: HashSet<String> = alone.map(|p| p.group_id.clone()).collect();
        used.extend(self.arrangement.lock().groups.values().cloned());
        for r in self.remotes() {
            let rows = r.read(Lists::GROUPS, |rows: &Rows| rows.groups.clone());
            out.extend(rows.into_iter().filter(|g| used.contains(&g.id)));
        }
        self.arrangement.lock().sort(&mut out, |g| &g.id);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_the_order_this_client_gave_them() {
        let a = Arrangement {
            order: vec!["b".into(), "m~x".into(), "a".into()],
            ..Arrangement::default()
        };
        let mut rows = vec!["a", "new", "b", "m~x"];
        a.sort(&mut rows, |r| r);
        assert_eq!(rows, ["b", "m~x", "a", "new"]);
        let mut rows = vec!["a", "b"];
        Arrangement::default().sort(&mut rows, |r| r);
        assert_eq!(rows, ["a", "b"]);
    }
}
