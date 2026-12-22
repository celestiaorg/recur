//! Workspaces in sandboxes, as their rows, strips and panel say it (`docs/places.md`, Sandboxes).

use gpui_kit::{App, Context};
use recur_domain::Workspace;
pub use recur_services::api::span_words;
use recur_services::api::{
    Sandbox, SandboxAction, SandboxChoice, SandboxKind, SandboxStart, SandboxState, Sandboxes,
    sandbox_of,
};
use recur_ui::IconName;
use recur_ui::widgets::ToastKind;

use crate::state::{AppState, PlaceMark, toast};

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// What it cost so far by what the provider documents; `None` when it costs nothing.
pub fn estimate_words(usd: Option<f64>) -> Option<String> {
    let usd = usd?;
    Some(match usd < 0.01 {
        true => "under $0.01 so far".into(),
        false => format!("about ${usd:.2} so far"),
    })
}

/// `4:12 PM`, or `Tue 4:12 PM` on another day.
fn clock(ms: i64, now: i64) -> String {
    use chrono::{Local, TimeZone};
    let at = |ms| Local.timestamp_millis_opt(ms).single();
    let (Some(t), Some(n)) = (at(ms), at(now)) else {
        return String::new();
    };
    match t.date_naive() == n.date_naive() {
        true => t.format("%-I:%M %p").to_string(),
        false => t.format("%a %-I:%M %p").to_string(),
    }
}

/// What the card says it does: its state, how long it ran and what it cost, joined by ` · `.
pub fn sandbox_status(b: &Sandbox, now: i64) -> String {
    use SandboxState as S;
    let head = |s: &str| match b.now.is_empty() {
        true => s.to_owned(),
        false => b.now.trim_end_matches(['.', '…']).to_owned(),
    };
    let up = (b.since != 0).then(|| span_words(now - b.since));
    let ran = (b.ran > 0).then(|| format!("ran {}", span_words(b.ran)));
    let (word, time) = match b.state {
        S::Starting if b.ran > 0 => (head("Waking"), None),
        S::Starting => (head("Starting"), None),
        S::Running => (head("Running"), up),
        S::NeedsYou if b.since == 0 => ("Asleep, waiting for your answer".into(), ran),
        S::NeedsYou => ("Waiting for your answer".into(), up),
        S::Asleep | S::Finished if b.deleted => (
            match b.saved {
                true => "Deleted · backup kept",
                false => "Deleted",
            }
            .into(),
            None,
        ),
        S::Finished => ("Finished and asleep".into(), ran),
        S::Asleep => ("Asleep".into(), ran),
        S::Lost => (
            match b.saved {
                true => "Lost · latest backup kept",
                false => "Lost · no backup",
            }
            .into(),
            None,
        ),
        S::Failed => ("Failed to start".into(), None),
    };
    let cost = time.is_some().then(|| estimate_words(b.estimate)).flatten();
    [Some(word), time, cost]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// When it sleeps, stops or wakes, as clock times; `None` when nothing is due.
pub fn sandbox_schedule(b: &Sandbox, now: i64) -> Option<String> {
    let stops = (b.ends > now).then(|| format!("stops by {}", clock(b.ends, now)));
    if b.since != 0 && !b.deleted {
        let first = match b.keep_until > now {
            true => format!("Kept awake until {}", clock(b.keep_until, now)),
            false => "Sleeps when idle".into(),
        };
        return Some(
            [Some(first), stops]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
        );
    }
    let asleep = !b.deleted && b.state != SandboxState::Lost && b.state != SandboxState::Failed;
    (asleep && b.next_due > now)
        .then(|| format!("Wakes at {} for a schedule", clock(b.next_due, now)))
}

pub fn state_word(s: SandboxState) -> &'static str {
    match s {
        SandboxState::Starting => "Starting",
        SandboxState::Running => "Running",
        SandboxState::NeedsYou => "Needs you",
        SandboxState::Asleep => "Asleep",
        SandboxState::Finished => "Finished",
        SandboxState::Lost => "Lost",
        SandboxState::Failed => "Failed to start",
    }
}

impl AppState {
    /// True when a row came, went or changed by this alone.
    pub(crate) fn read_sandboxes(&mut self) -> bool {
        let now = self.services.machines.sandboxes();
        let before = std::mem::replace(&mut self.sandboxes, now);
        let safe = |id: &str| {
            let mut boxes = self.sandboxes.boxes.iter();
            boxes.any(|b| b.workspace_id == id && b.safe && !b.moving_in)
        };
        let newly: Vec<String> = before
            .boxes
            .iter()
            .filter(|b| b.state == SandboxState::Starting && !b.safe && !b.moving_in)
            .filter(|b| b.ran == 0 && safe(&b.workspace_id))
            .map(|b| b.title.clone())
            .collect();
        self.newly_safe.extend(newly);
        // simplify: counts from when this app first saw it waking, so a wake already under way
        // at launch counts from then; the Manager's record has `began` if that ever matters.
        let waking = self.sandboxes.boxes.iter().filter(|b| b.waking());
        let since = |id: &String| self.waking.get(id).copied().unwrap_or_else(now_ms);
        self.waking = waking
            .map(|b| (b.workspace_id.clone(), since(&b.workspace_id)))
            .collect();
        let rows = |s: &Sandboxes| -> Vec<(String, Workspace)> {
            let rows = s.boxes.iter();
            rows.filter_map(|b| Some((b.workspace_id.clone(), b.row.clone()?)))
                .collect()
        };
        rows(&before) != rows(&self.sandboxes)
    }

    /// Says which sandboxes may be left alone now.
    pub(crate) fn tell_safe(&mut self, cx: &mut App) {
        for title in std::mem::take(&mut self.newly_safe) {
            let said = format!("Safe to close Recur: “{title}” is fully in its sandbox.");
            toast(ToastKind::Success, said, cx);
        }
    }

    /// The sandbox a workspace is in.
    pub fn sandbox(&self, id: &str) -> Option<&Sandbox> {
        let boxes = &self.sandboxes.boxes;
        if boxes.is_empty() {
            return None;
        }
        let own = boxes.iter().find(|b| b.workspace_id == id);
        let found = own.or_else(|| {
            // One that was made in it.
            let key = self.place(id)?;
            boxes.iter().find(|b| b.machine == key)
        })?;
        // One that is to move in is where it was.
        let there = !found.moving_in || self.place(id).as_deref() == Some(&*found.machine);
        there.then_some(found)
    }

    /// Since when a workspace's sandbox wakes, in Unix ms; `None` while it does not, or moves.
    pub fn waking_since(&self, id: &str) -> Option<i64> {
        let b = self.sandbox(id).filter(|_| self.moving(id).is_none())?;
        self.waking.get(&b.workspace_id).copied()
    }

    /// A sandbox that is made for a workspace which is not in it yet.
    pub fn sandbox_to_be(&self, id: &str) -> Option<&Sandbox> {
        let mut boxes = self.sandboxes.boxes.iter();
        let found = boxes.find(|b| b.workspace_id == id && b.moving_in);
        found.filter(|b| self.place(id).as_deref() != Some(&*b.machine))
    }

    /// Whether a person's action on a workspace wakes its sandbox first.
    pub fn sandbox_wakes(&self, id: &str) -> bool {
        self.sandbox(id).is_some_and(Sandbox::wakes)
    }

    /// The choice a "Runs on" key names.
    pub fn sandbox_choice(&self, key: &str) -> Option<&SandboxChoice> {
        let (provider, profile) = sandbox_of(key)?;
        let mut all = self.sandboxes.choices.iter();
        all.find(|c| c.provider == provider && c.profile == profile)
    }

    /// What closing Recur does to a sandbox that is being made.
    fn closing_line(&self) -> String {
        match self.services.machines.manager() {
            None => "Closing Recur pauses this until you reopen it.".into(),
            Some(m) => {
                let name = self.machines.iter().find(|x| x.key == m.key);
                let name = name.map_or("The Manager", |m| m.name.as_str());
                format!("Running on {name}. You can close Recur.")
            }
        }
    }

    /// What a sandbox does now and what that means, in a line or two.
    pub fn sandbox_line(&self, b: &Sandbox) -> String {
        let line = b.line(now_ms());
        match b.state == SandboxState::Starting && b.ran == 0 {
            true => format!("{line} {}", self.closing_line()),
            false => line,
        }
    }

    /// What a person must know about closing Recur: only when this app is the Manager, whose
    /// logins the box's agents use.
    pub fn sandbox_note(&self, b: &Sandbox) -> Option<&'static str> {
        let alive = b.since != 0 || b.state == SandboxState::Starting;
        let here = self.services.machines.manager().is_none();
        (alive && here && !b.deleted)
            .then_some("Agents here use this Mac's logins. Keep Recur open.")
    }

    /// "Backed up just now", "Last backup 3 hours ago", "Not backed up yet".
    pub fn sandbox_saved(&self, b: &Sandbox) -> Option<String> {
        let line = match self.saves.get(&b.workspace_id) {
            None if b.saved => return None,
            None => return Some("Not backed up yet".into()),
            Some(s) if s.saved_at == 0 => format!("Not backed up yet. {}", s.why),
            Some(s) => {
                let ago = crate::state::saved_ago(s.saved_at, now_ms());
                match b.unsaved || s.behind {
                    true => format!("Last backup {ago}. {}", s.why),
                    false => format!("Backed up {ago}. {}", s.why),
                }
            }
        };
        Some(line.trim().trim_end_matches('.').to_owned())
    }

    pub(crate) fn sandbox_mark(&self, b: &Sandbox) -> PlaceMark {
        let name = format!("{} on {}", b.profile_name, b.provider_name);
        // Its state in a word or two; its card says the rest.
        let status = sandbox_status(b, now_ms());
        let word = status.split(" · ").next().unwrap_or_default();
        let title = format!("{name} · {word}");
        PlaceMark {
            name,
            title: title.trim().to_owned(),
            offline: matches!(b.state, SandboxState::Lost | SandboxState::Failed),
            moving: false,
            sandbox: Some((b.state, b.since != 0)),
        }
    }

    pub fn toggle_sandbox_panel(&mut self, id: &str, cx: &mut Context<Self>) {
        let open = &mut self.overlays.sandbox;
        *open = match open.as_deref() == Some(id) {
            true => None,
            false => Some(id.to_owned()),
        };
        self.armed_sandbox = None;
        self.sandbox_menu = false;
        self.refresh_save(id, cx);
        cx.notify();
    }

    pub fn close_sandbox_panel(&mut self, cx: &mut Context<Self>) {
        self.armed_sandbox = None;
        self.sandbox_menu = false;
        if self.overlays.sandbox.take().is_some() {
            cx.notify();
        }
    }

    /// Asks once more before a box goes: the first press asks, the next one deletes by
    /// `action` (`Delete` saves first, `Discard` does not).
    pub fn delete_sandbox(&mut self, id: &str, action: SandboxAction, cx: &mut Context<Self>) {
        self.sandbox_menu = false;
        if self.armed_sandbox.is_some() {
            self.close_sandbox_panel(cx);
            return self.act_on_sandbox(id, action, cx);
        }
        self.armed_sandbox = Some(action);
        cx.notify();
    }

    /// Whether the panel asks to delete its sandbox.
    pub fn sandbox_armed(&self) -> bool {
        self.armed_sandbox.is_some()
    }

    pub fn disarm_sandbox(&mut self, cx: &mut Context<Self>) {
        self.armed_sandbox = None;
        cx.notify();
    }

    /// The panel's `⋯` menu.
    pub fn sandbox_menu(&self) -> bool {
        self.sandbox_menu
    }

    pub fn set_sandbox_menu(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sandbox_menu != open {
            self.sandbox_menu = open;
            cx.notify();
        }
    }

    pub fn act_on_sandbox(&mut self, id: &str, action: SandboxAction, cx: &mut Context<Self>) {
        let (manager, id) = (self.services.manager.clone(), id.to_owned());
        cx.spawn(async move |this, cx| {
            let done = manager.sandbox_action(&id, action).await;
            let _ = this.update(cx, |s, cx| {
                if let Err(e) = done {
                    toast(ToastKind::Error, e.message, cx);
                }
                s.read_sandboxes();
                cx.notify();
            });
        })
        .detach();
    }

    /// Has a copy of a workspace go into a new sandbox.
    /// A copy of a workspace goes into a new sandbox, by its place (`sandbox:<provider>/<profile>`).
    pub fn fork_into_sandbox(&mut self, id: &str, place: &str, cx: &mut Context<Self>) {
        let Some((provider, profile)) = sandbox_of(place) else {
            return;
        };
        let manager = self.services.manager.clone();
        let start = SandboxStart {
            provider: provider.to_owned(),
            profile: profile.to_owned(),
            workspace_id: id.to_owned(),
            fork: true,
            ..SandboxStart::default()
        };
        cx.spawn(async move |this, cx| {
            let started = manager.start_sandbox(&start).await;
            let _ = this.update(cx, |s, cx| {
                match started {
                    Ok(_) => toast(ToastKind::Success, "Starting a copy in a sandbox", cx),
                    Err(e) => toast(ToastKind::Error, e.message, cx),
                }
                s.read_sandboxes();
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn reload_sandbox_rows(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(all) = services.workspaces.list_workspaces().await {
                let _ = this.update(cx, |s, cx| {
                    s.set_workspaces_from_list(all, cx);
                    s.reload_pending_prompts(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// What a row shows of a sandbox.
pub fn sandbox_icon(state: SandboxState, runs: bool) -> IconName {
    match state {
        SandboxState::Starting => IconName::Loader,
        SandboxState::Lost | SandboxState::Failed => IconName::TriangleAlert,
        _ if runs => IconName::Box,
        _ => IconName::Moon,
    }
}

/// What a kind of provider is called.
pub fn kind_name(k: SandboxKind) -> &'static str {
    match k {
        SandboxKind::Docker => "Docker",
        SandboxKind::Vercel => "Vercel",
        SandboxKind::Incus => "Incus",
        SandboxKind::Sprites => "Sprites",
        SandboxKind::Apple => "Apple container",
        SandboxKind::Firecrab => "Firecracker (Firecrab)",
        SandboxKind::E2b => "E2B",
        SandboxKind::Instabox => "InstaBox",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_in_words() {
        assert_eq!(estimate_words(None), None);
        assert_eq!(estimate_words(Some(0.004)).unwrap(), "under $0.01 so far");
        assert_eq!(estimate_words(Some(1.234)).unwrap(), "about $1.23 so far");
    }

    #[test]
    fn what_the_card_says() {
        const MIN: i64 = 60_000;
        let now = 1_000 * 60 * MIN;
        let b = |state, f: &dyn Fn(&mut Sandbox)| {
            let mut b = Sandbox {
                state,
                estimate: Some(0.034),
                ..Sandbox::default()
            };
            f(&mut b);
            (sandbox_status(&b, now), sandbox_schedule(&b, now))
        };
        use SandboxState as S;
        let (status, schedule) = b(S::Running, &|b| {
            (b.since, b.ends) = (now - 22 * MIN, now + 9)
        });
        assert_eq!(status, "Running · 22 min · about $0.03 so far");
        assert!(
            schedule
                .unwrap()
                .starts_with("Sleeps when idle · stops by ")
        );
        let (_, kept) = b(S::Running, &|b| {
            (b.since, b.keep_until) = (now - MIN, now + 60 * MIN)
        });
        assert!(!kept.as_deref().unwrap().contains('·'), "{kept:?}");
        assert!(kept.unwrap().starts_with("Kept awake until "));
        let (status, schedule) = b(S::Asleep, &|b| b.ran = 60 * MIN);
        assert_eq!(
            (status.as_str(), schedule),
            ("Asleep · ran 1 h · about $0.03 so far", None)
        );
        let (_, wakes) = b(S::Asleep, &|b| b.next_due = now + MIN);
        assert!(wakes.unwrap().ends_with(" for a schedule"));
        let (status, _) = b(S::Finished, &|b| (b.deleted, b.saved) = (true, true));
        assert_eq!(status, "Deleted · backup kept");
        assert_eq!(
            b(S::Starting, &|b| b.now = "Cloning github.com…".into()).0,
            "Cloning github.com"
        );
        assert_eq!(b(S::Starting, &|b| b.ran = 5).0, "Waking");
        assert_eq!(b(S::Failed, &|_| {}).0, "Failed to start");
        assert_eq!(b(S::Lost, &|_| {}).0, "Lost · no backup");
    }
}
