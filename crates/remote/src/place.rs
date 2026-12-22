//! What a client knows about the ids of the places it is connected to: which place each
//! permanent workspace is at, and what a place's projects and pull requests are called here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use parking_lot::RwLock;
use recur_domain::{MACHINE_SEP, MAX_GENERATION, Workspace, bare_id, is_permanent, machine_of};
use recur_services::Error;
use recur_services::machines::WorkspaceCopy;
use serde::{Deserialize, Serialize};

use crate::protocol::{CallError, ErrorCode};

/// Of one place, and of those only heard of. Where they all are goes to every client in a frame,
/// and a machine may say anything.
const MAX_LISTED: usize = 20_000;
const MAX_HEARD: usize = 50_000;
const MAX_ID: usize = 300;

/// Where the workspaces with permanent ids are. One that nobody claims is here.
///
/// A claim is what a place says. The record is what was seen: the place that had a workspace
/// first, until that place let it go to another or no longer has it, or this process moved it.
/// A claim against the record changes nothing and is a [`Conflict`]. What a Manager says goes
/// before this process's own record, and this machine's own workspaces before everything.
#[derive(Default)]
pub(crate) struct Seats(RwLock<Claims>);

#[derive(Default)]
struct Claims {
    clock: u64,
    by_id: HashMap<String, Vec<Claim>>,
    record: BTreeMap<String, Record>,
    /// The Manager's record.
    told: BTreeMap<String, String>,
    /// The places this client reaches without its Manager.
    direct: HashSet<String>,
    /// The places that said what they have: what one no longer has may be another's.
    answered: HashSet<String>,
    /// The places that are sandboxes: none gets what is on record as another's by claiming it, and
    /// what was put in one is there whatever it lists.
    boxes: HashSet<String>,
    /// The record is not the one on disk.
    dirty: bool,
    /// The workspaces that another place has now than before.
    moved: BTreeSet<String>,
}

struct Claim {
    /// `None` is this machine.
    place: Option<String>,
    generation: i64,
    /// Where its machine let it go to.
    released: Option<String>,
    lost: bool,
    since: i64,
    /// It was in the place's list, not only heard of.
    listed: bool,
    /// When it was made, by the clock.
    at: u64,
}

/// Where a workspace is known to be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    /// Empty for this machine, when this process put it here.
    pub place: String,
    pub generation: i64,
    /// This process put it there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub put: bool,
    /// And the place has not listed it since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    /// The places whose claims a person decided against.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub over: BTreeSet<String>,
}

impl Record {
    pub fn at(&self) -> Option<&str> {
        Some(self.place.as_str()).filter(|p| !p.is_empty())
    }
}

/// A place that lists a workspace another place has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conflict {
    pub workspace: String,
    /// `None` is this machine.
    pub place: Option<String>,
    pub claimant: String,
    pub generation: i64,
}

impl Seats {
    /// The place that owns `id`: this machine, whatever others claim, until it let go of it; else
    /// the one on record; else of several that list it (a restored copy) the one with the highest
    /// generation, then the first key.
    pub fn owner(&self, id: &str) -> Option<String> {
        self.0.read().owner(id)
    }

    pub fn claimed(&self, id: &str) -> bool {
        self.0.read().known(id)
    }

    /// Whether `place` owns `id`.
    pub fn owns(&self, place: Option<&str>, id: &str) -> bool {
        self.0.read().owner(id).as_deref() == place
    }

    /// Whether `id` was put at `place`, by this process or the Manager, whatever that says itself.
    pub fn placed_at(&self, place: &str, id: &str) -> bool {
        let s = self.0.read();
        let told = s.told.get(id).map(String::as_str);
        told.or_else(|| s.record.get(id)?.at()) == Some(place)
    }

    /// Whether `place` owns `id` and did not let it go.
    pub fn holds(&self, place: Option<&str>, id: &str) -> bool {
        let s = self.0.read();
        s.owner(id).as_deref() == place && s.claim(id, place).is_none_or(|c| c.released.is_none())
    }

    /// Whether what `place` says about `id` is not its to say: another place owns it.
    pub fn elsewhere(&self, place: Option<&str>, id: &str) -> bool {
        is_permanent(id) && self.claimed(id) && !self.owns(place, id)
    }

    /// `place` was heard to have `id`. Another place's claim stands: hearing an id mentioned is
    /// no proof of having it.
    pub fn heard(&self, place: Option<&str>, id: &str) {
        let known = |claims: &[Claim]| match place {
            Some(_) => !claims.is_empty(),
            None => claims.iter().any(|c| c.place.is_none()),
        };
        {
            let s = self.0.read();
            if !is_permanent(id)
                || (place.is_some() && (id.len() > MAX_ID || s.by_id.len() >= MAX_HEARD))
                || s.by_id.get(id).is_some_and(|c| known(c))
                || (place.is_some() && s.record.contains_key(id))
            {
                return;
            }
        }
        let mut s = self.0.write();
        s.clock += 1;
        let at = s.clock;
        let claims = s.by_id.entry(id.to_owned()).or_default();
        if !known(claims) {
            claims.push(Claim {
                place: place.map(str::to_owned),
                generation: 0,
                released: None,
                lost: false,
                since: 0,
                listed: false,
                at,
            });
        }
    }

    /// The time before a place is asked what it has: what is heard after stays when the answer
    /// does not have it.
    pub fn now(&self) -> u64 {
        self.0.read().clock
    }

    /// What `place` had when this client last knew.
    pub fn cached<'a>(&self, place: &str, rows: impl Iterator<Item = Seat<'a>>) {
        self.list(Some(place), 0, rows);
    }

    /// All that `place` has, as it answered what was asked at `asked`. True when that gave a
    /// workspace another owner.
    pub fn listed<'a>(
        &self,
        place: Option<&str>,
        asked: u64,
        rows: impl Iterator<Item = Seat<'a>>,
    ) -> bool {
        if let Some(p) = place {
            self.0.write().answered.insert(p.to_owned());
        }
        self.list(place, asked, rows)
    }

    fn list<'a>(
        &self,
        place: Option<&str>,
        asked: u64,
        rows: impl Iterator<Item = Seat<'a>>,
    ) -> bool {
        let mut s = self.0.write();
        let mine = |claims: &[Claim]| claims.iter().any(|c| c.place.as_deref() == place);
        let most = place.map_or(usize::MAX, |_| MAX_LISTED);
        let rows = rows.filter(|r| is_permanent(r.id) && r.id.len() <= MAX_ID);
        let rows: Vec<Seat> = rows.take(most).collect();
        let ids = s
            .by_id
            .iter()
            .filter(|(_, c)| mine(c))
            .map(|(id, _)| id.as_str());
        let before: HashMap<String, (bool, Option<String>)> = ids
            .chain(rows.iter().map(|r| r.id))
            .map(|id| (id.to_owned(), (s.known(id), s.owner(id))))
            .collect();
        s.clock += 1;
        let at = s.clock;
        s.by_id.retain(|_, claims| {
            claims.retain(|c| c.place.as_deref() != place || c.at > asked);
            !claims.is_empty()
        });
        for r in rows {
            let generation = match s.may_say(r.id, r.generation) {
                true => r.generation,
                false => 0,
            };
            let claims = s.by_id.entry(r.id.to_owned()).or_default();
            claims.retain(|c| c.place.as_deref() != place);
            claims.push(Claim {
                place: place.map(str::to_owned),
                generation,
                released: r.released.map(str::to_owned),
                lost: r.lost,
                since: r.since,
                listed: true,
                at,
            });
        }
        let mut changed = false;
        for (id, (known, at)) in before {
            s.settle(&id);
            if s.owner(&id) != at {
                changed = true;
                if known && s.known(&id) {
                    s.moved.insert(id);
                }
            }
        }
        changed
    }

    /// This process put the workspace at `place` (a move, a restore, a human's choice between two
    /// that claim it), `None` being this machine: from now on it is there, whatever others claim.
    pub fn put(&self, id: &str, place: Option<&str>, generation: i64) {
        let mut s = self.0.write();
        let before = s.owner(id);
        let listed = s
            .claim(id, place)
            .is_some_and(|c| c.released.is_none() && c.generation >= generation);
        let record = Record {
            place: place.unwrap_or_default().to_owned(),
            generation,
            put: true,
            moved: !listed,
            over: BTreeSet::new(),
        };
        s.record.insert(id.to_owned(), record);
        s.dirty = true;
        if s.owner(id) != before {
            s.moved.insert(id.to_owned());
        }
    }

    /// The workspaces that another place has now than when this was last asked.
    pub fn take_moved(&self) -> BTreeSet<String> {
        if self.0.read().moved.is_empty() {
            return BTreeSet::new();
        }
        std::mem::take(&mut self.0.write().moved)
    }

    /// Whether `place` listed `id`.
    pub fn lists(&self, place: Option<&str>, id: &str) -> bool {
        self.0.read().claim(id, place).is_some_and(|c| c.listed)
    }

    /// Whether this client reaches a machine, not through its Manager. True when that gave a
    /// workspace another owner.
    pub fn direct(&self, place: &str, up: bool) -> bool {
        let mut s = self.0.write();
        let its = |id: &&String| s.record.get(*id).is_some_and(|r| r.place == place);
        let ids: Vec<String> = s.told.keys().filter(its).cloned().collect();
        let before: Vec<_> = ids.into_iter().map(|id| (s.owner(&id), id)).collect();
        match up {
            true => s.direct.insert(place.to_owned()),
            false => s.direct.remove(place),
        };
        let moved = before.into_iter().filter(|(at, id)| s.owner(id) != *at);
        let moved: Vec<String> = moved.map(|(_, id)| id).collect();
        let any = !moved.is_empty();
        s.moved.extend(moved);
        any
    }

    /// The Manager's record. True when that gave a workspace another owner.
    pub fn told(&self, placed: BTreeMap<String, String>) -> bool {
        let mut s = self.0.write();
        let ids = s.told.keys().chain(placed.keys());
        let before: HashMap<String, Option<String>> =
            ids.map(|id| (id.clone(), s.owner(id))).collect();
        s.told = placed;
        let moved: Vec<String> = before
            .into_iter()
            .filter(|(id, at)| s.owner(id) != *at)
            .map(|(id, _)| id)
            .collect();
        let any = !moved.is_empty();
        s.moved.extend(moved);
        any
    }

    /// Where every permanent workspace of another machine is.
    pub fn placed(&self) -> BTreeMap<String, String> {
        let s = self.0.read();
        let ids = s.record.keys().chain(s.by_id.keys());
        ids.filter_map(|id| Some((id.clone(), s.owner(id)?)))
            .collect()
    }

    /// What places have of a workspace that they let go.
    pub fn copies(&self, id: &str) -> Vec<WorkspaceCopy> {
        let s = self.0.read();
        let claims = s.by_id.get(id).into_iter().flatten();
        let copies = claims
            .filter(|c| c.released.is_some())
            .map(|c| WorkspaceCopy {
                machine: c.place.clone().unwrap_or_default(),
                generation: c.generation,
                lost: c.lost,
                at: c.since,
            });
        copies.collect()
    }

    /// The workspaces this process put on this machine.
    pub fn put_here(&self) -> Vec<String> {
        let s = self.0.read();
        let here = s.record.iter().filter(|(_, r)| r.put && r.at().is_none());
        here.map(|(id, _)| id.clone()).collect()
    }

    /// The places that list a workspace another place has.
    pub fn conflicts(&self) -> Vec<Conflict> {
        let s = self.0.read();
        let mut out = Vec::new();
        for (id, claims) in &s.by_id {
            let owner = s.owner(id);
            let over = |p: &String| s.record.get(id).is_some_and(|r| r.over.contains(p));
            for c in claims.iter().filter(|c| c.listed && c.released.is_none()) {
                let claimant = c.place.as_ref().filter(|p| !over(p));
                if let Some(claimant) = claimant.filter(|p| Some(*p) != owner.as_ref()) {
                    out.push(Conflict {
                        workspace: id.clone(),
                        place: owner.clone(),
                        claimant: claimant.clone(),
                        generation: c.generation,
                    });
                }
            }
        }
        out.sort_by(|a, b| (&a.workspace, &a.claimant).cmp(&(&b.workspace, &b.claimant)));
        out
    }

    /// The highest generation that is on record or that any place says it has.
    pub fn generation(&self, id: &str) -> i64 {
        let s = self.0.read();
        let said = s.by_id.get(id).into_iter().flatten().map(|c| c.generation);
        let known = s.record.get(id).map_or(0, |r| r.generation);
        said.max().unwrap_or(0).max(known)
    }

    /// Whether `generation` may be a workspace's, as a machine says. One without a next would keep
    /// the workspace there for good.
    pub fn may_say(&self, id: &str, generation: i64) -> bool {
        self.0.read().may_say(id, generation)
    }

    /// A person says that the workspace is where the record says, and not at `claimant`.
    pub fn decide(&self, id: &str, claimant: &str) {
        let mut s = self.0.write();
        if let Some(r) = s.record.get_mut(id) {
            s.dirty |= r.over.insert(claimant.to_owned());
        }
    }

    /// The record, for a place that lists a workspace of an earlier generation than was moved on.
    pub fn record(&self, id: &str) -> Option<Record> {
        self.0.read().record.get(id).cloned()
    }

    pub fn is_box(&self, place: &str) {
        self.0.write().boxes.insert(place.to_owned());
    }

    pub fn load(&self, record: BTreeMap<String, Record>) {
        self.0.write().record = record;
    }

    /// The record, when it is not the one last taken.
    pub fn take_dirty(&self) -> Option<BTreeMap<String, Record>> {
        let mut s = self.0.write();
        std::mem::take(&mut s.dirty).then(|| s.record.clone())
    }

    /// A machine was removed from this Recur, with what it had.
    pub fn forget(&self, place: &str) {
        self.listed(Some(place), u64::MAX, std::iter::empty());
        let mut s = self.0.write();
        let before = s.record.len();
        s.record.retain(|_, r| r.place != place);
        s.dirty |= s.record.len() != before;
        s.answered.remove(place);
        s.boxes.remove(place);
        let ids: Vec<String> = s.by_id.keys().cloned().collect();
        ids.iter().for_each(|id| s.settle(id));
    }
}

/// A workspace as a place lists it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seat<'a> {
    pub id: &'a str,
    pub generation: i64,
    /// The machine it was released to; empty when that is not said.
    pub released: Option<&'a str>,
    pub lost: bool,
    /// When it was released.
    pub since: i64,
}

impl<'a> From<&'a Workspace> for Seat<'a> {
    fn from(w: &'a Workspace) -> Self {
        Self {
            id: &w.id,
            generation: w.generation,
            released: w.released.as_ref().map(|r| r.to.machine.as_str()),
            lost: w.released.as_ref().is_some_and(|r| r.lost),
            since: w.released.as_ref().map_or(0, |r| r.at),
        }
    }
}

impl Claims {
    fn known(&self, id: &str) -> bool {
        self.by_id.contains_key(id) || self.record.contains_key(id) || self.told.contains_key(id)
    }

    fn may_say(&self, id: &str, generation: i64) -> bool {
        let known = self.record.get(id).map_or(0, |r| r.generation);
        (0..=known.max(MAX_GENERATION)).contains(&generation)
    }

    fn claim(&self, id: &str, place: Option<&str>) -> Option<&Claim> {
        let claims = self.by_id.get(id)?;
        claims.iter().find(|c| c.place.as_deref() == place)
    }

    fn owner(&self, id: &str) -> Option<String> {
        if self.claim(id, None).is_some_and(|c| c.released.is_none()) {
            return None;
        }
        let record = self.record.get(id).map(Record::at);
        // A machine this client reaches itself says whether it still has it.
        let has = |p: &str| {
            let claim = self.claim(id, Some(p));
            self.direct.contains(p) && claim.is_some_and(|c| c.listed && c.released.is_none())
        };
        if let Some(place) = self.told.get(id)
            && !record.flatten().is_some_and(has)
        {
            return Some(place.clone());
        }
        if let Some(at) = record {
            return at.map(str::to_owned);
        }
        self.best(id, |_| true)?.place.clone()
    }

    fn best(&self, id: &str, f: impl Fn(&&Claim) -> bool) -> Option<&Claim> {
        let rank = |c: &&Claim| {
            let key = std::cmp::Reverse(c.place.clone());
            (
                c.released.is_none(),
                c.place.is_none(),
                c.listed,
                c.generation,
                key,
            )
        };
        self.by_id.get(id)?.iter().filter(f).max_by_key(rank)
    }

    /// Brings the record of `id` up to date with the claims.
    fn settle(&mut self, id: &str) {
        let has = |c: &Claim| c.listed && c.released.is_none();
        // It came back here; who had it before says nothing when it goes on from here.
        let back = self.claim(id, None).is_some_and(has);
        if back && self.record.get(id).is_some_and(|r| !r.put) {
            self.record.remove(id);
            self.dirty = true;
            return;
        }
        let next = match self.record.get(id) {
            None => {
                let here = self.claim(id, None).and_then(|c| c.released.as_deref());
                let to = here.and_then(|to| self.claim(id, Some(to)).filter(|c| has(c)));
                to.or_else(|| self.best(id, |c| c.place.is_some() && has(c)))
            }
            Some(r) => match self.claim(id, r.at()) {
                // It has not arrived, or is of before it did.
                None if r.moved || r.at().is_some_and(|p| !self.answered.contains(p)) => return,
                Some(c) if r.moved && (!c.listed || c.generation < r.generation) => return,
                None if r.put && r.at().is_some_and(|p| self.boxes.contains(p)) => return,
                None => self.best(id, |c| {
                    let place = c.place.as_ref();
                    place.is_some_and(|p| !self.boxes.contains(p)) && has(c)
                }),
                // Only where its owner let it go to.
                Some(Claim {
                    released: Some(to), ..
                }) => match self.claim(id, Some(to)).filter(|c| has(c)) {
                    Some(c) => Some(c),
                    None => return,
                },
                Some(c) => Some(c),
            },
        };
        let known = self.record.get(id);
        let next = next.and_then(|c| {
            let same = known.filter(|r| r.at() == c.place.as_deref());
            let over = same.map(|r| r.over.clone()).unwrap_or_default();
            let same = same.filter(|r| r.put);
            let put = same.is_some();
            Some(Record {
                // Only what this process put here is on record.
                place: match &c.place {
                    None if put => String::new(),
                    place => place.clone()?,
                },
                put,
                // Machines that have it too are told this one, which its place does not choose.
                generation: same.map_or(c.generation, |r| r.generation),
                moved: false,
                over,
            })
        });
        if self.record.get(id) != next.as_ref() {
            self.dirty = true;
            match next {
                Some(r) => self.record.insert(id.to_owned(), r),
                None => self.record.remove(id),
            };
        }
    }
}

/// A place's own ids, by what they are called here, and back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "BTreeMap<String, String>", into = "BTreeMap<String, String>")]
pub(crate) struct TwoWay {
    shown: BTreeMap<String, String>,
    own: BTreeMap<String, String>,
}

impl From<BTreeMap<String, String>> for TwoWay {
    fn from(shown: BTreeMap<String, String>) -> Self {
        let own = shown.iter().map(|(o, s)| (s.clone(), o.clone())).collect();
        Self { shown, own }
    }
}

impl From<TwoWay> for BTreeMap<String, String> {
    fn from(t: TwoWay) -> Self {
        t.shown
    }
}

impl TwoWay {
    pub fn own(&self, shown: &str) -> Option<&str> {
        self.own.get(shown).map(String::as_str)
    }

    pub fn insert(&mut self, own: String, shown: String) {
        self.own.insert(shown.clone(), own.clone());
        self.shown.insert(own, shown);
    }
}

/// The projects and pull requests that are also somewhere else and take their id from there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Names {
    pub projects: TwoWay,
    pub prs: TwoWay,
}

/// One place's ids as this client shows them.
pub(crate) struct Place {
    pub key: String,
    names: RwLock<Arc<Names>>,
    pub seats: Arc<Seats>,
}

impl Place {
    pub fn new(key: String, seats: Arc<Seats>) -> Self {
        Self {
            key,
            names: RwLock::default(),
            seats,
        }
    }

    pub fn names(&self) -> Arc<Names> {
        Arc::clone(&self.names.read())
    }

    pub fn set_names(&self, names: Names) {
        *self.names.write() = Arc::new(names);
    }

    /// An id of the place, prefixed. A place knows no other's ids: one that looks like another's
    /// gets this place's prefix like any, so it names nothing of the other's.
    pub fn id(&self, id: &str) -> String {
        match machine_of(id) {
            _ if id.is_empty() => String::new(),
            Some(m) if m == self.key => id.to_owned(),
            _ => format!("{}{MACHINE_SEP}{id}", self.key),
        }
    }

    pub fn workspace(&self, id: &str) -> String {
        if !is_permanent(id) {
            return self.id(id);
        }
        self.seats.heard(Some(&self.key), id);
        id.to_owned()
    }

    pub fn project(&self, id: &str) -> String {
        let shown = self.names.read().projects.shown.get(id).cloned();
        shown.unwrap_or_else(|| self.id(id))
    }

    pub fn pr(&self, id: &str) -> String {
        let shown = self.names.read().prs.shown.get(id).cloned();
        shown.unwrap_or_else(|| self.id(id))
    }

    /// The place's own id of `id`; another machine's is an error.
    pub fn own_id(&self, id: &str) -> Result<String, CallError> {
        match machine_of(id) {
            Some(m) if m == self.key => Ok(bare_id(id).to_owned()),
            None if id.is_empty() => Ok(String::new()),
            _ => Err(CallError::new(
                ErrorCode::BadArgs,
                format!("{id} is on another machine"),
            )),
        }
    }

    pub fn own_workspace(&self, id: &str) -> Result<String, CallError> {
        if is_permanent(id) {
            return Ok(id.to_owned());
        }
        self.own_id(id)
    }

    pub fn own_project(&self, id: &str) -> Result<String, CallError> {
        let own = self.names.read().projects.own.get(id).cloned();
        match own {
            Some(own) => Ok(own),
            None => self.own_id(id).map_err(|_| {
                let e = Error::not_there("this project is not on that machine yet");
                e.into()
            }),
        }
    }

    pub fn own_pr(&self, id: &str) -> Result<String, CallError> {
        let own = self.names.read().prs.own.get(id).cloned();
        own.map_or_else(|| self.own_id(id), Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: &str = "recur.toasty-bagel_k7mq2xf9";

    fn seat(generation: i64, released: Option<&str>) -> Seat<'_> {
        Seat {
            id: W,
            generation,
            released,
            lost: false,
            since: 0,
        }
    }

    fn list(s: &Seats, place: Option<&str>, generation: i64) -> bool {
        s.listed(place, u64::MAX, [seat(generation, None)].into_iter())
    }

    #[test]
    fn one_place_owns_a_workspace() {
        let s = Seats::default();
        assert_eq!(s.owner(W), None, "unknown is here");
        s.heard(Some("m2"), W);
        s.heard(Some("m1"), W);
        assert_eq!(s.owner(W).as_deref(), Some("m2"), "the first heard of");

        // Who lists it has it, and a later claim does not take it.
        list(&s, Some("m1"), 0);
        assert_eq!(s.owner(W).as_deref(), Some("m1"));
        assert!(!list(&s, Some("m2"), 9));
        assert_eq!(s.owner(W).as_deref(), Some("m1"));
        let conflict = Conflict {
            workspace: W.into(),
            place: Some("m1".into()),
            claimant: "m2".into(),
            generation: 9,
        };
        assert_eq!(s.conflicts(), [conflict]);
        list(&s, None, 0);
        assert_eq!(s.owner(W), None, "this machine's is this machine's");
        list(&s, Some("m1"), 12);
        assert_eq!(s.owner(W), None);

        // What it released is where it released it to, and nowhere else.
        s.listed(None, u64::MAX, [seat(0, Some("m1"))].into_iter());
        assert_eq!(s.owner(W).as_deref(), Some("m1"));
    }

    #[test]
    fn a_workspace_goes_where_its_owner_let_it_go() {
        let s = Seats::default();
        list(&s, Some("m1"), 3);
        list(&s, Some("m9"), 99);
        s.listed(Some("m1"), u64::MAX, [seat(3, Some("m2"))].into_iter());
        assert_eq!(
            s.owner(W).as_deref(),
            Some("m1"),
            "the copy is what is left"
        );
        assert!(list(&s, Some("m2"), 4));
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        // The copy is discarded, and what a third place claims is still only a claim.
        s.listed(Some("m1"), u64::MAX, std::iter::empty());
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        assert_eq!(s.conflicts().len(), 1);
        // Gone from its owner, it is whoever has it.
        s.listed(Some("m2"), u64::MAX, std::iter::empty());
        assert_eq!(s.owner(W).as_deref(), Some("m9"));
    }

    #[test]
    fn what_this_process_moved_stays_where_it_put_it() {
        let s = Seats::default();
        list(&s, Some("m1"), 1);
        s.put(W, Some("m2"), 2);
        assert_eq!(s.owner(W).as_deref(), Some("m2"), "before it lists it");
        list(&s, Some("m1"), 1);
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        assert_eq!(s.conflicts().len(), 1, "the old owner is back");
        list(&s, Some("m2"), 2);
        let r = s.record(W).unwrap();
        assert!(!r.moved && r.generation == 2);
        // What others are superseded by is what this process did, not what that place says.
        list(&s, Some("m2"), 9);
        assert_eq!(s.record(W).unwrap().generation, 2);
        assert_eq!(s.generation(W), 9);
        list(&s, Some("m2"), 2);

        // The record outlives the process.
        let again = Seats::default();
        again.load(s.take_dirty().unwrap());
        assert!(s.take_dirty().is_none());
        list(&again, Some("m1"), 7);
        assert_eq!(again.owner(W).as_deref(), Some("m2"));
    }

    #[test]
    fn a_sandbox_gets_nothing_by_claiming_it() {
        let s = Seats::default();
        for b in ["m", "e"] {
            s.is_box(b);
        }
        s.put(W, Some("m"), 1);
        list(&s, Some("m"), 1);
        // Made again, it has nothing yet; and another says that it has it.
        list(&s, Some("e"), 9);
        s.listed(Some("m"), u64::MAX, std::iter::empty());
        assert!(s.owns(Some("m"), W));
        list(&s, Some("e"), 9);
        assert!(s.owns(Some("m"), W));
        // What a machine has no more is not a sandbox's either, and another machine's.
        let s = Seats::default();
        s.is_box("e");
        list(&s, Some("a"), 1);
        list(&s, Some("e"), 9);
        s.listed(Some("a"), u64::MAX, std::iter::empty());
        assert!(!s.record(W).is_some_and(|r| r.place == "e"));
    }

    #[test]
    fn what_this_process_put_here_is_here() {
        let s = Seats::default();
        list(&s, Some("m1"), 1);
        assert!(s.take_moved().is_empty(), "new, not moved");
        s.put(W, None, 2);
        assert_eq!(s.owner(W), None, "before it is listed");
        list(&s, Some("m1"), 1);
        assert_eq!(s.owner(W), None);
        list(&s, None, 2);
        assert!(s.record(W).is_some_and(|r| r.put && r.at().is_none()));
        assert!(s.take_moved().contains(W));
        // It is let go to another, as any.
        s.listed(None, u64::MAX, [seat(3, Some("m2"))].into_iter());
        assert_eq!(s.owner(W), None, "not there yet");
        list(&s, Some("m2"), 3);
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        assert!(s.take_moved().contains(W));
        assert!(s.record(W).is_some_and(|r| !r.put));
    }

    #[test]
    fn the_managers_word_goes_before_the_record() {
        let s = Seats::default();
        list(&s, Some("m1"), 1);
        assert!(s.told([(W.to_owned(), "m2".to_owned())].into()));
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        // But for one that this client reaches itself, which lets it go or goes away.
        assert!(s.direct("m1", true));
        assert_eq!(s.owner(W).as_deref(), Some("m1"));
        s.listed(Some("m1"), u64::MAX, [seat(1, Some("m2"))].into_iter());
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        list(&s, Some("m1"), 1);
        assert_eq!(s.owner(W).as_deref(), Some("m1"));
        assert!(s.direct("m1", false));
        assert_eq!(s.owner(W).as_deref(), Some("m2"));
        list(&s, None, 0);
        assert_eq!(s.owner(W), None, "never over this machine's");
        assert!(!s.told(BTreeMap::new()));
    }

    #[test]
    fn a_list_does_not_take_back_what_was_heard_after_it_was_asked_for() {
        let seats = Seats::default();
        let asked = seats.now();
        seats.heard(Some("m1"), W);
        seats.listed(Some("m1"), asked, std::iter::empty());
        assert_eq!(seats.owner(W).as_deref(), Some("m1"));
        seats.listed(Some("m1"), seats.now(), std::iter::empty());
        assert_eq!(seats.owner(W), None);
    }

    /// Where everything is goes to every client in one frame.
    #[test]
    fn a_machine_lists_so_many_workspaces_and_no_more() {
        let s = Seats::default();
        let name = |n: u32| {
            let letter = |d: u32| char::from(b'a' + (n >> (4 * d) & 15) as u8);
            let unique: String = (0..8).map(letter).collect();
            format!("recur.toasty-bagel_{unique}")
        };
        let ids: Vec<String> = (0..300_000).map(name).collect();
        assert!(is_permanent(&ids[7]));
        let row = |id| Seat {
            id,
            ..seat(0, None)
        };
        s.listed(Some("m1"), u64::MAX, ids.iter().map(|id| row(id)));
        let size = |s: &Seats| serde_json::to_vec(&s.placed()).unwrap().len();
        assert!(size(&s) < 4 << 20, "{}", size(&s));
        let heard = Seats::default();
        ids.iter().for_each(|id| heard.heard(Some("m1"), id));
        assert!(size(&heard) < 4 << 20, "{}", size(&heard));
        s.listed(Some("m2"), u64::MAX, [seat(0, None)].into_iter());
        assert_eq!(s.owner(W).as_deref(), Some("m2"), "another's are there");
    }

    #[test]
    fn only_permanent_ids_have_seats() {
        let seats = Seats::default();
        seats.heard(Some("m1"), "recur.toasty-bagel");
        assert!(!seats.claimed("recur.toasty-bagel"));
        // This machine has it whoever else was heard to.
        seats.heard(Some("m1"), W);
        seats.heard(None, W);
        assert_eq!(seats.owner(W), None);
    }
}
