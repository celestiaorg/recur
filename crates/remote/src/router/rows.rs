//! A machine's last known lists, kept on disk so a start without it still shows them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use futures::future::join_all;
use parking_lot::Mutex;
use recur_domain::{
    AttentionCounts, BriefingSnapshot, InboxItem, PermissionRequest, Pr, Project, ProjectGroup,
    Resource, ScheduledPrompt, UserQuestion, Workspace, WorkspaceChatTab,
};
use recur_services::Services;
use recur_services::api::TerminalDockChrome;
use recur_services::machines::Known;
use serde::{Deserialize, Serialize};

use crate::ids::{self, Rule};
use crate::place::{Names, Seat};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Rows {
    pub projects: Vec<Project>,
    pub groups: Vec<ProjectGroup>,
    pub workspaces: Vec<Workspace>,
    pub prs: Vec<Pr>,
    pub inbox: Vec<InboxItem>,
    pub attention: AttentionCounts,
    pub briefing: BriefingSnapshot,
    pub dock: Vec<TerminalDockChrome>,
    pub schedules: Vec<ScheduledPrompt>,
    pub app_chats: Vec<WorkspaceChatTab>,
    pub resource: Resource,
    pub known: Option<Arc<Known>>,
    /// What the rows call the machine's joined projects and pull requests.
    pub names: Names,
    /// Waiting requests do not outlive their host's process.
    #[serde(skip)]
    pub permissions: Vec<PermissionRequest>,
    #[serde(skip)]
    pub questions: Vec<UserQuestion>,
    /// Reads so far, and the one each list is of.
    #[serde(skip)]
    reads: u64,
    #[serde(skip)]
    read: [u64; 14],
}

pub(super) type Renames = BTreeMap<String, String>;

/// A set of lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Lists(u16);

impl Lists {
    pub const NONE: Self = Self(0);
    pub const PROJECTS: Self = Self(1);
    pub const GROUPS: Self = Self(1 << 1);
    pub const WORKSPACES: Self = Self(1 << 2);
    pub const PRS: Self = Self(1 << 3);
    pub const INBOX: Self = Self(1 << 4);
    pub const ATTENTION: Self = Self(1 << 5);
    pub const BRIEFING: Self = Self(1 << 6);
    pub const DOCK: Self = Self(1 << 7);
    pub const SCHEDULES: Self = Self(1 << 8);
    pub const APP_CHATS: Self = Self(1 << 9);
    pub const RESOURCE: Self = Self(1 << 10);
    pub const PERMISSIONS: Self = Self(1 << 11);
    pub const QUESTIONS: Self = Self(1 << 12);
    pub const KNOWN: Self = Self(1 << 13);
    pub const PROJECT_ROWS: Self = Self::PROJECTS.and(Self::GROUPS).and(Self::SCHEDULES);
    pub const ALL: Self = Self((1 << 14) - 1);

    pub const fn and(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn has(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The position of a single list.
    pub fn index(self) -> usize {
        self.0.trailing_zeros() as usize
    }

    pub fn has_index(self, i: usize) -> bool {
        self.0 & (1 << i) != 0
    }

    /// The part of these that is in `other`, and the rest.
    pub fn split(self, other: Self) -> (Self, Self) {
        (Self(self.0 & other.0), Self(self.0 & !other.0))
    }

    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl Rows {
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            tracing::warn!("{}: {e}", path.display());
            Self::default()
        })
    }

    /// Calls projects and pull requests by other ids.
    pub fn rename(&mut self, projects: &Renames, prs: &Renames) {
        let mut each = |rule: &Rule, s: &str| {
            let to = match rule {
                Rule::Project => projects.get(s).cloned(),
                Rule::Pr => prs.get(s).cloned(),
                Rule::Target => s
                    .strip_prefix("pr:")
                    .and_then(|id| prs.get(id))
                    .map(|id| format!("pr:{id}")),
                _ => None,
            };
            Ok(to.unwrap_or_else(|| s.to_owned()))
        };
        macro_rules! lists {
            ($($field:ident $method:ident;)*) => {$(
                let renamed = serde_json::to_value(&self.$field).and_then(|mut v| {
                    let _ = ids::walk(ids::$method.ret, &mut v, &mut each);
                    serde_json::from_value(v)
                });
                match renamed {
                    Ok(v) => self.$field = v,
                    Err(e) => tracing::warn!("{}: {e}", stringify!($field)),
                }
            )*};
        }
        lists! {
            projects R_PROJECTS_LIST_PROJECTS;
            workspaces R_WORKSPACES_LIST_WORKSPACES;
            prs R_PRS_LIST_PRS;
            inbox R_INBOX_GET_INBOX;
            attention R_WORKSPACES_ATTENTION_COUNTS;
            briefing R_BRIEFING_GET_BRIEFING;
            dock R_TERMINAL_LIST_TERMINAL_DOCK_CHROME;
            schedules R_PROJECTS_LIST_SCHEDULED_PROMPTS;
            questions R_QUESTIONS_LIST_PENDING_QUESTIONS;
            permissions R_PERMISSIONS_LIST_PENDING_PERMISSIONS;
        }
    }

    pub fn seats(&self) -> impl Iterator<Item = Seat<'_>> {
        self.workspaces.iter().map(Seat::from)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_json(path, self)
    }
}

pub(super) fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // In one write: serde_json makes one of each comma.
    let json = serde_json::to_vec(v)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&json)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Asks the machine for `lists` and returns those that changed and those it did not answer,
/// which keep their last rows, as they do when what was asked later is here already. Of each answer stays what `own` leaves, before anybody sees it.
pub(super) async fn fetch(
    s: &Services,
    rows: &Mutex<Rows>,
    lists: Lists,
    own: &(dyn Fn(&mut Rows) + Sync),
) -> (Lists, Lists) {
    let read = {
        let mut rows = rows.lock();
        rows.reads += 1;
        rows.reads
    };
    let outcome = Mutex::new((Lists::NONE, Lists::NONE));
    let mut asks: Vec<futures::future::BoxFuture<'_, ()>> = Vec::new();
    macro_rules! ask {
        ($($list:ident $field:ident $call:expr;)*) => {$(
            if lists.has(Lists::$list) {
                let (rows, outcome) = (rows, &outcome);
                asks.push(Box::pin(async move {
                    match $call.await {
                        Ok(v) => {
                            let mut rows = rows.lock();
                            let last = &mut rows.read[Lists::$list.index()];
                            if *last > read {
                                return;
                            }
                            *last = read;
                            let before = std::mem::replace(&mut rows.$field, v);
                            own(&mut rows);
                            if rows.$field != before {
                                let mut o = outcome.lock();
                                o.0 = o.0.and(Lists::$list);
                            }
                        }
                        Err(e) => {
                            tracing::debug!("remote {}: {e}", stringify!($field));
                            let mut o = outcome.lock();
                            o.1 = o.1.and(Lists::$list);
                        }
                    }
                }));
            }
        )*};
    }
    ask! {
        PROJECTS projects s.projects.list_projects();
        GROUPS groups s.projects.list_project_groups();
        WORKSPACES workspaces s.workspaces.list_workspaces();
        PRS prs s.prs.list_prs();
        INBOX inbox s.inbox.get_inbox();
        ATTENTION attention s.workspaces.attention_counts();
        BRIEFING briefing briefing(s);
        DOCK dock s.terminal.list_terminal_dock_chrome();
        SCHEDULES schedules s.projects.list_scheduled_prompts("");
        APP_CHATS app_chats s.briefing.list_app_chats();
        RESOURCE resource s.settings.get_resource();
        PERMISSIONS permissions s.permissions.list_pending_permissions();
        QUESTIONS questions s.questions.list_pending_questions();
        KNOWN known known(s);
    }
    join_all(asks).await;
    outcome.into_inner()
}

/// Without the time it was made, which is always new.
async fn briefing(s: &Services) -> recur_services::Result<BriefingSnapshot> {
    let mut b = s.briefing.get_briefing().await?;
    b.generated_at = 0;
    Ok(b)
}

async fn known(s: &Services) -> recur_services::Result<Option<Arc<Known>>> {
    let (settings, models, loops, policies, prompts) = futures::try_join!(
        s.settings.get_settings(),
        s.settings.list_model_catalog(),
        s.bundle.list_loops(),
        s.bundle.list_policies(),
        s.bundle.list_prompt_actions(),
    )?;
    Ok(Some(Arc::new(Known {
        settings,
        models,
        loops,
        policies,
        prompts,
    })))
}

#[cfg(test)]
mod late {
    use recur_services::fake::{Fake, Overrides, hold};

    use super::*;

    /// Reads of one machine overlap: what was asked first may be answered last.
    #[tokio::test]
    async fn an_older_answer_does_not_take_back_a_newer_one() {
        let (answer, release) = hold();
        let first = Mutex::new(Some(answer));
        let opts = Overrides::default().list_workspaces(move |seed, ()| {
            let held = first.lock().take();
            held.unwrap_or_else(|| Ok(seed.workspaces.clone()).into())
        });
        let s = Fake::fresh(opts).services();
        let rows = Mutex::new(Rows::default());
        let old = fetch(&s, &rows, Lists::WORKSPACES, &|_| {});
        let new = async {
            let (changed, _) = fetch(&s, &rows, Lists::WORKSPACES, &|_| {}).await;
            assert!(changed.has(Lists::WORKSPACES));
            release.send(Ok(Vec::new()));
        };
        let ((changed, _), ()) = futures::join!(old, new);
        assert!(!changed.has(Lists::WORKSPACES));
        assert!(!rows.lock().workspaces.is_empty());
    }
}
