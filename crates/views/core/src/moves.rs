//! Workspaces on their way between machines, and what is left of them (`docs/places.md`).

use gpui_kit::{App, AppContext as _, Context, Task};
use recur_services::api::{MoveStep, WorkspaceMove};
use recur_services::machines::{MachineState, MovePlace, WorkspaceCopy};
use recur_ui::widgets::ToastKind;

use crate::state::{AppState, toast};

/// A copy that a move leaves goes by itself a moment later; until then it is not worth a word.
const SETTLES: i64 = 30_000;

/// "this machine" at the start of a line.
pub fn capital(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The open picker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MoveTo {
    pub workspace_id: String,
    /// Its machine is away: it goes on from its save.
    pub recover: bool,
}

impl AppState {
    pub(crate) fn read_moves(&mut self) {
        self.moves = self.services.machines.moves();
    }

    pub fn move_of(&self, id: &str) -> Option<&WorkspaceMove> {
        self.moves.iter().find(|m| m.workspace_id == id)
    }

    /// A move that is under way.
    pub fn moving(&self, id: &str) -> Option<&WorkspaceMove> {
        self.move_of(id).filter(|m| !m.over())
    }

    /// Nothing new may start on it until it is there.
    pub fn held_for_move(&self, id: &str) -> bool {
        self.moving(id).is_some()
    }

    /// The machine a move names, as this client calls it.
    pub fn move_place(&self, key: &str, name: &str) -> String {
        let machine = self.machines.iter().find(|m| m.key == key);
        match (key, machine) {
            ("", _) => "this machine".into(),
            (_, Some(m)) => m.name.clone(),
            _ if !name.is_empty() => name.into(),
            _ => "another machine".into(),
        }
    }

    /// What a move does now, in a line.
    pub fn move_line(&self, m: &WorkspaceMove) -> String {
        let to = self.move_place(&m.to, &m.to_name);
        match (m.step, m.recover) {
            (MoveStep::Failed, false) => {
                return format!(
                    "Not moved to {to}: the workspace is where it was. {}",
                    m.error
                );
            }
            (MoveStep::Arrived, _) => {
                return format!(
                    "{} lacks files this project copies: {}.",
                    capital(&to),
                    m.files.join(", ")
                );
            }
            (MoveStep::Failed, true) => return format!("It cannot go on on {to}. {}", m.error),
            _ => {}
        }
        match self.move_detail(m) {
            d if d.is_empty() => format!("{}.", self.move_title(m)),
            d => format!("{}. {d}", self.move_title(m)),
        }
    }

    /// "Moving to big box", without a stop.
    pub fn move_title(&self, m: &WorkspaceMove) -> String {
        let to = self.move_place(&m.to, &m.to_name);
        match m.recover {
            true => format!("Continuing on {to}"),
            false => format!("Moving to {to}"),
        }
    }

    /// What an under-way move does or waits for now; empty when there is nothing to add.
    pub fn move_detail(&self, m: &WorkspaceMove) -> String {
        match (m.waits.is_empty(), m.step) {
            (false, _) => format!("Waiting for {}.", m.waits.trim_end_matches('.')),
            (_, MoveStep::Turn) if self.waits_for_answer(&m.workspace_id) => {
                "The agent is waiting for your answer. The move starts when its turn ends.".into()
            }
            (_, MoveStep::Turn) => {
                "The move starts when the agent's turn ends. New messages are sent once it arrives."
                    .into()
            }
            _ if m.now.is_empty() => String::new(),
            _ => format!("{}.", m.now),
        }
    }

    fn waits_for_answer(&self, id: &str) -> bool {
        self.permission_requests
            .iter()
            .any(|p| p.workspace_id == id)
    }

    /// Whether the workspace can be moved at all: others are there, and it is no project's own
    /// copy.
    pub fn can_move(&self, id: &str) -> bool {
        (!self.machines.is_empty() || !self.sandboxes.choices.is_empty())
            && self.moving(id).is_none()
            && self.sandbox_to_be(id).is_none()
            && self.workspace(id).is_some_and(|w| {
                !w.is_main && !w.archived && w.host_pr_id.trim().is_empty() && w.released.is_none()
            })
            && !self.out_of_reach(id)
    }

    /// Its machine does not answer, and there is a save to go on from.
    pub fn can_recover(&self, id: &str) -> bool {
        let stuck = self.moving(id).is_some_and(|m| m.can_recover);
        let saved = self.saves.get(id).is_some_and(|s| s.saved_at != 0)
            || self.sandbox(id).is_some_and(|b| b.saved);
        let away = self.out_of_reach(id)
            && self
                .machine(id)
                .is_none_or(|m| !matches!(m.state, MachineState::Connecting));
        stuck || away && saved && self.moving(id).is_none()
    }

    pub fn move_places(&self, to: &MoveTo) -> Vec<MovePlace> {
        let project = self
            .workspace(&to.workspace_id)
            .map(|w| w.project_id.clone());
        let machines = &self.services.machines;
        machines.move_places(&to.workspace_id, &project.unwrap_or_default(), to.recover)
    }

    /// Copies on other machines that a person has to decide about.
    pub fn copies(&self, id: &str) -> Vec<WorkspaceCopy> {
        if self.machines.is_empty() || self.moving(id).is_some() {
            return Vec::new();
        }
        let now = chrono::Utc::now().timestamp_millis();
        let mut all = self.services.machines.copies(id);
        all.retain(|c| {
            let here = c.machine.is_empty()
                || self
                    .machines
                    .iter()
                    .any(|m| m.key == c.machine && m.connected());
            here && (c.lost || now - c.at > SETTLES)
        });
        all
    }

    pub fn open_move(&mut self, workspace_id: &str, cx: &mut Context<Self>) {
        let recover = self.can_recover(workspace_id);
        if !recover && !self.can_move(workspace_id) {
            return;
        }
        self.overlays.close_palettes();
        self.overlays.move_to = Some(MoveTo {
            workspace_id: workspace_id.to_owned(),
            recover,
        });
        cx.notify();
    }

    /// For a workspace no machine lists any more.
    pub fn open_recover(&mut self, workspace_id: &str, cx: &mut Context<Self>) {
        self.overlays.close_palettes();
        self.overlays.move_to = Some(MoveTo {
            workspace_id: workspace_id.to_owned(),
            recover: true,
        });
        cx.notify();
    }

    pub fn close_move(&mut self, cx: &mut Context<Self>) {
        if self.overlays.move_to.take().is_some() {
            cx.notify();
        }
    }

    pub fn start_move(&mut self, id: &str, key: &str, stop: bool, cx: &mut Context<Self>) {
        // What is on screen goes along as it is now.
        if let Some(flush) = self.session_flusher.clone() {
            flush(cx);
        }
        let manager = self.services.manager.clone();
        let (id, key) = (id.to_owned(), key.to_owned());
        self.call_move(cx, async move {
            manager.move_workspace(&id, &key, stop).await.map(drop)
        });
    }

    pub fn recover_workspace(&mut self, id: &str, key: &str, cx: &mut Context<Self>) {
        let manager = self.services.manager.clone();
        let (id, key) = (id.to_owned(), key.to_owned());
        self.call_move(
            cx,
            async move { manager.recover_workspace(&id, &key).await },
        );
    }

    /// Calls it off, or puts a failed one away.
    pub fn cancel_move(&mut self, id: &str, cx: &mut Context<Self>) {
        let (manager, id) = (self.services.manager.clone(), id.to_owned());
        self.call_move(cx, async move { manager.cancel_move(&id).await });
    }

    /// A person's yes to copying the files a move names.
    pub fn copy_missing(&mut self, id: &str, cx: &mut Context<Self>) {
        let (manager, id) = (self.services.manager.clone(), id.to_owned());
        self.call_move(cx, async move { manager.copy_missing_files(&id).await });
    }

    pub fn retry_move(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(m) = self.move_of(id).filter(|m| m.over()).cloned() else {
            return;
        };
        match m.recover {
            true => self.recover_workspace(id, &m.to, cx),
            false => self.start_move(id, &m.to, false, cx),
        }
    }

    /// Whether the next press discards a copy.
    pub fn copy_armed(&self, id: &str, machine: &str) -> bool {
        self.armed_copy
            .as_ref()
            .is_some_and(|(w, m)| w == id && m == machine)
    }

    /// Asks once more before work that is nowhere else goes.
    pub fn discard_copy(&mut self, id: &str, machine: &str, cx: &mut Context<Self>) {
        if self.copy_armed(id, machine) {
            self.armed_copy = None;
            return self.end_copy(id, machine, false, cx);
        }
        self.armed_copy = Some((id.to_owned(), machine.to_owned()));
        cx.notify();
    }

    pub fn end_copy(&mut self, id: &str, machine: &str, keep: bool, cx: &mut Context<Self>) {
        let machines = self.services.machines.clone();
        let (id, machine) = (id.to_owned(), machine.to_owned());
        cx.spawn(async move |this, cx| {
            let ended = machines.end_copy(&id, &machine, keep).await;
            let _ = this.update(cx, |s, cx| match ended {
                Err(e) => toast(ToastKind::Error, e.message, cx),
                Ok(kept) if keep && !kept.is_empty() => {
                    toast(ToastKind::Success, "Kept as a workspace of its own", cx);
                    cx.notify();
                }
                Ok(_) => s.changed_places(cx),
            });
        })
        .detach();
    }

    fn changed_places(&mut self, cx: &mut Context<Self>) {
        self.read_moves();
        cx.notify();
    }

    fn call_move(
        &mut self,
        cx: &mut Context<Self>,
        call: impl Future<Output = recur_services::Result<()>> + 'static,
    ) {
        cx.spawn(async move |this, cx| {
            let done = call.await;
            let _ = this.update(cx, |s, cx| {
                if let Err(e) = done {
                    toast(ToastKind::Error, e.message, cx);
                }
                s.changed_places(cx);
            });
        })
        .detach();
    }

    /// Programs that run in the workspace's terminals: a move ends them.
    pub fn running_programs(&self, id: &str, cx: &App) -> Task<Vec<String>> {
        let Ok(services) = self.services.on(id) else {
            return Task::ready(Vec::new());
        };
        let id = id.to_owned();
        cx.background_spawn(async move {
            let all = services.terminal.list_terminals(&id).await;
            let busy = all
                .unwrap_or_default()
                .into_iter()
                .filter(|t| t.busy && !t.exited);
            busy.map(|t| t.title).collect()
        })
    }
}
