//! The desktop's services: the local ones plus every saved machine's (`docs/remote.md`, Routing).
//!
//! A call goes to the machine its ids name. Lists are the local rows at once plus the last known
//! rows of each machine ([`rows`]); a machine's changes arrive as events on the one hub. Calls
//! without a machine go straight to the local services.

mod custom;
mod hosts;
mod joins;
mod machines;
mod managing;
mod moves;
mod ports;
mod remote;
mod rows;
mod sandboxes;
mod saving;
mod setups;
mod viewers;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use parking_lot::{Mutex, RwLock};
use recur_domain::{AttentionCounts, MACHINE_SEP, Resource, bare_text, is_permanent, machine_of};
use recur_services::events::MachinesChanged;
use recur_services::{AppEvent, Error, EventHub, Result, Services};

use crate::place::Seats;
use joins::{Arrangement, Joined};
use managing::Relays;
use remote::Remote;
use rows::Lists;
use sandboxes::ONLY_A_BOX;

pub use hosts::{Installer, Progress};
pub use machines::Tokens;
pub(crate) use managing::{Offer, RawEvent};
pub use sandboxes::{Drivers, ShippedDrivers};
pub(crate) use viewers::RouterHooks;

pub struct RouterOptions {
    /// Where the saved machines and their last rows are kept.
    pub data_dir: PathBuf,
    pub tokens: Arc<dyn Tokens>,
    /// This machine's permanent id, which is never added.
    pub machine_id: Option<String>,
    /// This device's name on the machines it pairs with.
    pub device_name: String,
}

pub struct Router {
    local: Services,
    /// Local events, every machine's, and what the views emit.
    hub: EventHub,
    handle: tokio::runtime::Handle,
    opts: RouterOptions,
    machines: RwLock<Vec<Arc<Remote>>>,
    seats: Arc<Seats>,
    joined: Mutex<Joined>,
    /// Rows are renamed by one at a time.
    joining: Mutex<()>,
    arrangement: Mutex<Arrangement>,
    /// Saves are written one at a time, in order.
    saving: tokio::sync::Mutex<()>,
    /// By client; the window is [`WINDOW`].
    focus: Mutex<BTreeMap<u64, Focus>>,
    /// The machines' events as they come, for a server.
    relays: Relays,
    saver: Arc<saving::Saver>,
    setups: setups::Setups,
    mover: moves::Mover,
    boxes: sandboxes::Boxes,
    /// Whether a client that has its machines through this process looks at a workspace.
    looks: Mutex<Option<Looks>>,
    /// Where tests stop this process.
    fault: Mutex<Option<Fault>>,
    forwards: ports::Forwards,
    hosts: hosts::Hosts,
    /// The local totals last seen: an event carries one machine's only.
    totals: Mutex<(AttentionCounts, Resource)>,
    me: Weak<Router>,
}

type Looks = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;
type Fault = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The client that is this process's window.
const WINDOW: u64 = 0;

/// What a client looks at; each machine is told its share.
#[derive(Default)]
struct Focus {
    app: bool,
    /// Bumped by every call, so the same chat focused again is sent again.
    calls: u64,
    chat: (String, String),
    app_chat: Option<String>,
    occluded: bool,
    watched: String,
}

impl Router {
    /// `local` plus the machines saved in the data dir, which start connecting at once.
    pub fn start(
        local: Services,
        handle: &tokio::runtime::Handle,
        opts: RouterOptions,
    ) -> (Arc<Self>, Services) {
        if let Err(e) = crate::client::use_iroh_key(&opts.data_dir) {
            tracing::warn!("remote: iroh key: {e}");
        }
        let router = Arc::new_cyclic(|me| Self {
            saver: saving::Saver::new(&opts.data_dir, me.clone()),
            mover: moves::Mover::new(&opts.data_dir, me.clone()),
            boxes: sandboxes::Boxes::new(&opts.data_dir, me.clone()),
            looks: Mutex::default(),
            hosts: hosts::Hosts::new(&opts.data_dir),
            local,
            hub: EventHub::new(),
            handle: handle.clone(),
            opts,
            machines: RwLock::default(),
            seats: Arc::default(),
            joined: Mutex::default(),
            joining: Mutex::default(),
            arrangement: Mutex::default(),
            saving: tokio::sync::Mutex::default(),
            focus: Mutex::new(BTreeMap::from([(WINDOW, Focus::default())])),
            relays: Relays::default(),
            setups: setups::Setups::default(),
            fault: Mutex::default(),
            forwards: ports::Forwards::default(),
            totals: Mutex::default(),
            me: me.clone(),
        });
        let me = Arc::downgrade(&router);
        router.local.events().forward(move |ev| {
            let Some(router) = me.upgrade() else {
                return false;
            };
            router.publish_local(ev);
            true
        });
        router.load_arrangement();
        router.load_placement();
        router.load_boxes();
        router.load_machines();
        router.load_moves();
        let me = Arc::clone(&router);
        router.handle.spawn(async move {
            let _ = me.local_workspaces().await;
            if let Ok(list) = me.local.projects.list_projects().await {
                me.know_projects(&list).await;
            }
            if let Ok(list) = me.local.prs.list_prs().await {
                me.know_prs(&list).await;
            }
            if let Some(own) = me.own_key() {
                me.catch_up(&own).await;
            }
        });
        let services = router.services();
        (router, services)
    }

    /// Publishes a local or (qualified) remote event to this client, with totals merged.
    fn publish(&self, ev: AppEvent) {
        if matches!(&ev, AppEvent::MachinesChanged(m) if m.rows) {
            self.sweep_forwards();
        }
        self.hub.publish(match ev {
            AppEvent::AttentionUpdated(mut a) => {
                a.counts = self.merge_attention();
                AppEvent::AttentionUpdated(a)
            }
            AppEvent::ResourceUpdated(_) => AppEvent::ResourceUpdated(self.merge_resource()),
            ev => ev,
        });
    }

    fn publish_local(&self, ev: &AppEvent) {
        match ev {
            AppEvent::AttentionUpdated(a) => self.totals.lock().0 = a.counts.clone(),
            AppEvent::ResourceUpdated(r) => self.totals.lock().1 = r.clone(),
            AppEvent::WorkspaceUpdated(w) => {
                let id = &w.workspace_id;
                self.seats.heard(None, id);
                // Perhaps it moved here, and only the list says so.
                if !self.seats.owns(None, id)
                    && is_permanent(id)
                    && let Some(me) = self.me.upgrade()
                {
                    let id = id.clone();
                    self.handle.spawn(async move {
                        if me.local_workspaces().await.is_ok() && me.seats.owns(None, &id) {
                            me.publish(AppEvent::MachinesChanged(MachinesChanged {
                                rows: true,
                                ..Default::default()
                            }));
                        }
                    });
                }
            }
            _ => {}
        }
        if let Some(own) = self.own_key() {
            self.save_event(&own, ev);
        }
        self.merged_in_box(ev);
        // The copy a move left here goes, not the workspace another machine has under its id.
        if let AppEvent::WorkspaceDeleted(w) = ev
            && self.seats.elsewhere(None, &w.workspace_id)
        {
            return;
        }
        if let Some(ev) = self.pr_event(None, ev.clone()) {
            self.publish(ev);
        }
    }

    fn own_key(&self) -> Option<String> {
        recur_domain::machine_key(self.opts.machine_id.as_deref()?)
    }

    /// Where tests stop this process.
    #[doc(hidden)]
    pub fn set_fault_hook(&self, f: impl Fn(&str) -> bool + Send + Sync + 'static) {
        *self.fault.lock() = Some(Arc::new(f));
    }

    async fn fault(&self, point: &str) {
        let hook = self.fault.lock().clone();
        if hook.is_some_and(|f| f(point)) {
            std::future::pending::<()>().await;
        }
    }

    /// Tells this router which workspaces a server's clients look at, by machine and own id.
    pub(crate) fn set_looks(&self, f: impl Fn(&str, &str) -> bool + Send + Sync + 'static) {
        *self.looks.lock() = Some(Box::new(f));
    }

    /// The services this process's clients use: this machine's and every other's.
    pub fn services(self: &Arc<Self>) -> Services {
        let mut services = Services::new(Arc::clone(self), self.hub.clone());
        services.machines = Arc::clone(self) as _;
        services
    }

    fn remotes(&self) -> Vec<Arc<Remote>> {
        self.machines.read().clone()
    }

    fn remote(&self, key: &str) -> Option<Arc<Remote>> {
        self.machines.read().iter().find(|m| m.key == key).cloned()
    }

    /// The machine of an id that is on one machine only; `None` is this one.
    fn place_of(&self, id: &str) -> Option<String> {
        match machine_of(id) {
            Some(key) => Some(key.to_owned()),
            None => self.seats.owner(id),
        }
    }

    /// The machine a call that names `ids` is for; `None` is this one. Empty ids are anywhere's.
    /// A workspace, or anything that is on one machine, decides; then a pull request; then a
    /// project ([`Router::project_home`]).
    fn key_of(&self, ids: &[Named<'_>]) -> Result<Option<String>> {
        let different = || Error::new("these are on different machines");
        let one = |at: Vec<Option<String>>| match at.split_first() {
            Some((first, rest)) if rest.iter().all(|k| k == first) => Ok(Some(first.clone())),
            Some(_) => Err(different()),
            None => Ok(None),
        };
        let ids = || ids.iter().filter(|n| !n.id().is_empty());
        let on_one = ids().filter_map(|n| match n {
            Named::Id(id) => Some(self.place_of(id)),
            _ => None,
        });
        let prs = ids().filter_map(|n| match n {
            Named::Pr(id) => Some(self.pr_place(id)),
            _ => None,
        });
        let projects = || {
            ids().filter_map(|n| match n {
                Named::Project(id) => Some(self.project_home(id)),
                _ => None,
            })
        };
        let key = match (one(on_one.collect())?, one(prs.collect())?) {
            (Some(key), _) | (None, Some(key)) => key,
            (None, None) => {
                let home = one(projects().collect())?.flatten();
                // It is shown for its workspace's sake, and nobody's to set.
                if home.as_deref().is_some_and(|key| self.is_box(key)) {
                    return Err(Error::new(ONLY_A_BOX));
                }
                home
            }
        };
        // A machine's own proxy checks the projects it is asked about.
        if key.is_none() && projects().any(|p| p.is_some()) {
            return Err(different());
        }
        Ok(key)
    }

    /// Whether a machine, by key, is a sandbox.
    pub(crate) fn is_box(&self, key: &str) -> bool {
        self.remote(key).is_some_and(|r| r.is_sandbox())
    }

    fn route(&self, ids: &[Named<'_>]) -> Result<Option<Services>> {
        self.key_of(ids)?
            .map(|key| self.on_machine(&key))
            .transpose()
    }

    fn on_machine(&self, key: &str) -> Result<Services> {
        self.remote(key)
            .ok_or_else(|| Error::new("that machine was removed"))?
            .services()
    }

    /// Reads back what a call to a machine changed, so a list that follows shows it.
    async fn wrote(&self, ids: &[Named<'_>], lists: Lists) {
        let Ok(Some(key)) = self.key_of(ids) else {
            return;
        };
        if let Some(r) = self.remote(&key)
            && let Ok(s) = r.services()
        {
            r.fetch(&s, lists).await;
        }
    }

    /// For what opens something on the machine it runs on.
    fn here(&self, ids: &[Named<'_>]) -> Result<()> {
        match self.key_of(ids)? {
            None => Ok(()),
            Some(_) => Err(Error::new("This is on another machine")),
        }
    }
}

/// An id among a call's arguments.
#[derive(Clone, Copy)]
enum Named<'a> {
    Id(&'a str),
    Pr(&'a str),
    Project(&'a str),
}

impl<'a> Named<'a> {
    fn id(&self) -> &'a str {
        match self {
            Self::Id(id) | Self::Pr(id) | Self::Project(id) => id,
        }
    }
}

/// Prose without the prefixes a client put in it.
fn bare(text: &str) -> Cow<'_, str> {
    if text.contains(MACHINE_SEP) {
        Cow::Owned(bare_text(text))
    } else {
        Cow::Borrowed(text)
    }
}

include!(concat!(env!("OUT_DIR"), "/router.rs"));
