//! Sandboxes as a Manager has them and its clients show them (`docs/places.md`, Sandboxes). The
//! calls are [`super::ManagerService`]'s.

use std::collections::BTreeMap;

use recur_domain::{UserQuestion, Workspace, WorkspaceStart};
use serde::{Deserialize, Serialize};

/// Where sandboxes are made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxProvider {
    /// Empty for a new one.
    pub id: String,
    pub name: String,
    pub kind: SandboxKind,
    /// Docker: a context's name, or a machine reached over ssh (`[user@]host[:port]` or a name
    /// of the ssh config). Both empty: the Manager's own engine.
    pub context: String,
    /// Docker over ssh, an Incus or Firecrab server, or the Mac of Apple container:
    /// `[user@]host[:port]` or a name of the ssh config, as ssh reaches it from the Manager.
    pub ssh: String,
    /// Vercel's.
    pub team: String,
    pub project: String,
    /// A self-hosted E2B: its domain, or its API's URL. Empty for E2B's own.
    pub server: String,
    /// A key is stored. It is written and never read back.
    pub has_key: bool,
    /// Vercel's region for its sandboxes; empty for Vercel's default.
    pub region: String,
    /// An image (an E2B template, an InstaBox template or snapshot) instead of Recur's own; it needs a shell, apt and git.
    pub image: String,
    /// A virtual machine instead of a container: Incus, where the server has KVM.
    pub vm: bool,
    /// Turned off: New workspace does not offer it. What runs there goes on.
    pub off: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SandboxKind {
    #[default]
    Docker,
    Vercel,
    Incus,
    Sprites,
    /// Apple's `container`, on a Mac with Apple silicon and macOS 26.
    Apple,
    /// Firecracker microVMs through Firecrab, on a Linux server or this machine.
    Firecrab,
    E2b,
    Instabox,
}

/// A Docker context of the Manager's user (`docker context ls`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DockerContext {
    pub name: String,
    pub endpoint: String,
    pub current: bool,
}

/// What a provider answered.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxCheck {
    /// Who the key is, in the provider's words.
    pub name: String,
    pub running: i64,
    /// What it documents about money; empty when it costs nothing by itself.
    pub prices: Vec<SandboxPrice>,
    pub prices_url: String,
    /// The longest a sandbox runs at a stretch, in minutes; 0 has no end.
    pub max_run_min: i64,
    pub limits_network: bool,
    /// Its sandboxes end by themselves when they are done and Recur is closed.
    pub stops_when_done: bool,
    /// It keeps snapshots, so a project can start ready.
    pub snapshots: bool,
    /// It runs containers only: it cannot start virtual machines there.
    pub no_vms: bool,
    /// Why it cannot be used, and what to do: the words of what failed, and after an empty line
    /// what a person does. Empty when it can be used.
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxPrice {
    pub what: String,
    pub usd: f64,
    pub per: String,
}

/// What a sandbox is like, on any provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxProfile {
    /// Empty for a new one.
    pub id: String,
    pub name: String,
    pub cpus: i64,
    pub memory_mb: i64,
    /// After so many minutes it stops by itself, with nobody there.
    pub run_min: i64,
    /// At the latest, also while an agent works.
    pub cap_min: i64,
    /// It sleeps so many minutes after the last work.
    pub idle_min: i64,
    pub network: SandboxNetwork,
    /// Domains besides the default ones.
    pub domains: Vec<String>,
    /// A finished one is deleted once its save is kept; otherwise it sleeps.
    pub delete_finished: bool,
    /// Its agents ask before they run what needs approval.
    pub ask: bool,
}

impl Default for SandboxProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            cpus: 2,
            memory_mb: 4096,
            run_min: 60,
            cap_min: 240,
            idle_min: 10,
            network: SandboxNetwork::Default,
            domains: Vec::new(),
            delete_finished: false,
            ask: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SandboxNetwork {
    /// The git host, package registries and the profile's domains; models through the Manager.
    #[default]
    Default,
    /// The profile's domains only.
    Only,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxLimits {
    /// How many may run at once.
    pub at_once: i64,
    /// Of all of them together in a calendar month; 0 for none.
    pub month_hours: i64,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            at_once: 4,
            month_hours: 100,
        }
    }
}

/// A row's state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SandboxState {
    #[default]
    Starting,
    Running,
    NeedsYou,
    Asleep,
    /// Its work is over; it sleeps, or was deleted once its save was kept.
    Finished,
    Lost,
    /// It could not start, and nothing runs.
    Failed,
}

/// One sandbox.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Sandbox {
    pub workspace_id: String,
    /// The machine it is, by key.
    pub machine: String,
    pub title: String,
    pub profile: String,
    pub profile_name: String,
    pub provider: String,
    pub provider_name: String,
    pub kind: SandboxKind,
    pub state: SandboxState,
    /// What happens now, for people. Empty when the state says it.
    pub now: String,
    /// Why it is as it is, and what can be done.
    pub why: String,
    /// Everything is in the sandbox: whoever asked may go away.
    pub safe: bool,
    /// The box is gone; the newest save is what is left.
    pub deleted: bool,
    /// Work may be on its disk that no save has.
    pub unsaved: bool,
    /// There is a save of its workspace.
    pub saved: bool,
    /// Since when it runs and when it stops, in Unix ms; 0 while it does not run.
    pub since: i64,
    pub ends: i64,
    pub keep_until: i64,
    /// How long it ran in all, in ms, until `as_of`; it goes on from there while it runs.
    pub ran: i64,
    pub as_of: i64,
    /// At most, in US dollars, by what the provider documents; `None` without prices.
    pub estimate: Option<f64>,
    /// What it may reach, for people.
    pub network: String,
    /// The workspace that is to move into it.
    pub moving_in: bool,
    /// When the next wakeup of it is due.
    pub next_due: i64,
    /// Its row, while its machine does not list it, and what joins its project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<Workspace>,
    pub join_key: String,
    /// What it asks a person while it does not run, in its own ids.
    pub questions: Vec<UserQuestion>,
}

impl SandboxChoice {
    pub fn place(&self) -> String {
        sandbox_place(&self.provider, &self.profile)
    }

    /// "Large on Vercel", where a list has every pair.
    pub fn label(&self) -> String {
        format!("{} on {}", self.name, self.provider_name)
    }
}

impl Sandbox {
    /// A person's action on it waits until it runs.
    pub fn wakes(&self) -> bool {
        matches!(
            self.state,
            SandboxState::Asleep | SandboxState::Finished | SandboxState::NeedsYou
        ) && self.since == 0
    }

    /// It was asleep and is on its way up again.
    pub fn waking(&self) -> bool {
        self.state == SandboxState::Starting && self.ran > 0
    }

    /// Why its chats take nothing, where nothing that is sent could wake it.
    pub fn closed(&self) -> Option<&'static str> {
        match self.state {
            SandboxState::Lost => Some("Sandbox lost"),
            SandboxState::Failed => Some("Sandbox failed to start"),
            SandboxState::Starting if self.ran == 0 => Some("Sandbox is starting"),
            _ => None,
        }
    }

    /// What it does now and what that means, in a line or two.
    pub fn line(&self, now: i64) -> String {
        use SandboxState as S;
        let head = |s: &str| match self.now.is_empty() {
            true => s.to_owned(),
            false => format!("{}.", self.now.trim_end_matches(['.', '…'])),
        };
        let with = |s: &str| format!("{s} {}", self.why).trim().to_owned();
        match self.state {
            S::Starting if self.ran > 0 => head("Waking."),
            S::Starting => head("Starting sandbox."),
            S::Running if self.since != 0 && self.ends != 0 => format!(
                "{} Stops in {} or sooner.",
                head("Running."),
                span_words(self.ends - now)
            ),
            S::Running => head("Running."),
            S::NeedsYou if self.since == 0 => with("Asleep, waiting for your answer."),
            S::NeedsYou => "Waiting for your answer.".into(),
            S::Finished if self.deleted => {
                with("Finished and deleted. Send a message to start a new sandbox from the backup.")
            }
            S::Asleep if self.deleted => {
                with("Deleted. Send a message to start a new sandbox from the backup.")
            }
            S::Finished if self.since == 0 => {
                with("Finished and asleep. Send a message or open a terminal to wake it.")
            }
            S::Asleep if self.unsaved => {
                with("Asleep. Its disk has work that isn't backed up yet.")
            }
            S::Finished | S::Asleep => {
                with("Asleep. Send a message or open a terminal to wake it.")
            }
            S::Lost => format!(
                "{} {}",
                with("Lost."),
                match self.saved {
                    true => "Latest backup kept.",
                    false => "No backup.",
                }
            ),
            S::Failed => with("Sandbox failed to start."),
        }
    }
}

/// `45 s`, `12 min`, `3 h`, `3 h 20 min`.
pub fn span_words(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    match secs {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => match s % 3600 / 60 {
            0 => format!("{} h", s / 3600),
            m => format!("{} h {m} min", s / 3600),
        },
    }
}

/// What a place is called that is a new sandbox: `sandbox:<provider>/<profile>`.
pub const NEW_SANDBOX: &str = "sandbox:";

/// The place of a new sandbox of `profile` at `provider`.
pub fn sandbox_place(provider: &str, profile: &str) -> String {
    format!("{NEW_SANDBOX}{provider}/{profile}")
}

/// The provider and profile a place of a new sandbox names.
pub fn sandbox_of(place: &str) -> Option<(&str, &str)> {
    place.strip_prefix(NEW_SANDBOX)?.split_once('/')
}

/// What a picker offers: a profile at a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxChoice {
    pub provider: String,
    pub profile: String,
    pub name: String,
    pub provider_name: String,
    pub kind: SandboxKind,
    pub cpus: i64,
    pub memory_mb: i64,
    pub run_min: i64,
    pub asks: bool,
    /// Why none can start now.
    pub why_not: String,
}

/// What every client is told.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Sandboxes {
    pub choices: Vec<SandboxChoice>,
    pub boxes: Vec<Sandbox>,
    /// What does this, for "you may close".
    pub manager: String,
}

/// Settings > Sandboxes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxSettings {
    pub providers: Vec<SandboxProvider>,
    /// What each answered last, by id.
    pub checks: BTreeMap<String, SandboxCheck>,
    pub profiles: Vec<SandboxProfile>,
    pub limits: SandboxLimits,
    /// Of this month, in ms.
    pub used: i64,
    pub orphans: Vec<SandboxOrphan>,
    pub prepared: Vec<SandboxPrepared>,
    /// The check that uses a person's own account, by provider: its lines so far.
    pub live: BTreeMap<String, SandboxLive>,
}

/// A box at a provider that this Manager made and has no record of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxOrphan {
    pub provider: String,
    pub name: String,
    pub running: bool,
    /// The workspace it was made for, by its label.
    pub label: String,
}

/// A project that starts ready at a provider: a snapshot of a sandbox with its code and setup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxPrepared {
    pub provider: String,
    pub project_id: String,
    /// What happens now; empty when it is over.
    pub now: String,
    pub error: String,
    /// When it was taken, in Unix ms; 0 when there is none.
    pub at: i64,
    /// The base moved since.
    pub behind: bool,
}

impl SandboxPrepared {
    /// How it is: "Ready, built 2 h ago.", "Cloning…", or what went wrong.
    pub fn line(&self, now: i64) -> String {
        match () {
            _ if !self.error.is_empty() => self.error.clone(),
            _ if !self.now.is_empty() => format!("{}…", self.now.trim_end_matches('…')),
            _ if self.behind => "Base branch moved; rebuilding.".into(),
            _ if self.at == 0 => "Not built yet.".into(),
            _ => format!("Ready, built {} ago.", span_words(now - self.at)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxLive {
    pub running: bool,
    pub lines: Vec<SandboxLine>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxLine {
    pub what: String,
    /// `None` while it is looked at or was not.
    pub as_assumed: Option<bool>,
    pub found: String,
}

/// Setting Incus or Firecrab up where they run, for a person to agree to first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxSetup {
    /// The server's own name for its system.
    pub system: String,
    /// What was found: the system, the engine and its version, and what it needs there.
    pub found: Vec<SandboxLine>,
    /// Run there in this order, exactly as they are here: as root for Incus, as the user who
    /// signs in for Firecrab. Empty when it is ready.
    pub commands: Vec<String>,
    /// Nothing there asks a password, so Install runs them itself.
    pub sudo: bool,
    /// Otherwise a terminal here runs this, where the person types the password.
    pub terminal: String,
    pub notes: Vec<String>,
    /// Why Recur cannot do it, with the manual steps.
    pub blocked: String,
}

/// A new sandbox: for new work, or for a workspace that moves into it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SandboxStart {
    pub provider: String,
    pub profile: String,
    /// New work. Its id is the Manager's to choose.
    pub start: WorkspaceStart,
    /// The workspace to move into it, when that is not empty.
    pub workspace_id: String,
    /// A copy of it moves, with its changes and its first chat, and it stays.
    pub fork: bool,
    /// Once its turn is over, or at once with `stop`.
    pub stop: bool,
}

/// What a person does to a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SandboxAction {
    Wake,
    Sleep,
    /// Stays awake for an hour from now.
    Keep,
    /// Once its newest state is kept.
    Delete,
    /// With what no save has.
    Discard,
    /// Starts again what failed.
    Retry,
    /// Gives up one that did not start.
    Cancel,
    /// Takes one whose box is gone off the list. Its saves stay a week.
    Remove,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_names_provider_and_profile() {
        let place = sandbox_place("p1", "f2");
        assert_eq!(place, "sandbox:p1/f2");
        assert_eq!(sandbox_of(&place), Some(("p1", "f2")));
        assert_eq!(sandbox_of("sandbox:f2"), None);
        assert_eq!(sandbox_of("machine"), None);
    }

    #[test]
    fn times_in_words() {
        assert_eq!(span_words(45_000), "45 s");
        assert_eq!(span_words(12 * 60_000), "12 min");
        assert_eq!(span_words(180 * 60_000), "3 h");
        assert_eq!(span_words(200 * 60_000), "3 h 20 min");
        assert_eq!(span_words(-5), "0 s");
    }

    #[test]
    fn what_a_row_says() {
        let b = |state, f: &dyn Fn(&mut Sandbox)| {
            let mut b = Sandbox {
                state,
                ..Sandbox::default()
            };
            f(&mut b);
            b.line(0)
        };
        use SandboxState as S;
        let runs = |b: &mut Sandbox| (b.since, b.ends) = (1, 50 * 60_000);
        assert_eq!(b(S::Running, &runs), "Running. Stops in 50 min or sooner.");
        assert_eq!(
            b(S::Starting, &|b| b.now = "Cloning github.com".into()),
            "Cloning github.com."
        );
        assert!(b(S::Asleep, &|b| b.why = "It stopped by itself.".into()).ends_with("by itself."));
        assert!(b(S::Finished, &|b| b.deleted = true).contains("from the backup"));
        assert!(b(S::NeedsYou, &|_| {}).starts_with("Asleep, waiting"));
    }
}
