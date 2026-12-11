//! Putting `recur-host` on a machine over ssh, updating it and taking it off again: what would
//! change there, a person's yes, and how it goes.

use std::time::Duration;

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Div, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use recur_services::api::{HostJob, HostPlan};
use recur_services::machines::{Machine, VersionNote};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::style::button_label;
use recur_ui::text::{TextStyled, span, text};
use recur_ui::widgets::ToastKind;
use recur_view_core::toast;

use crate::style::{
    Head, Row, code, copy, ctrl, danger_btn, desc_text, hsla, status_head, tbtn_label, tog, tokens,
};
use crate::view::SettingsView;

const POLL: Duration = Duration::from_millis(400);

/// Where a flow shows: the row that adds a machine, or a machine's page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum At {
    Add,
    Page,
}

#[derive(Default)]
pub(super) struct Flow {
    /// An ssh name, or a machine's key.
    id: String,
    uninstall: bool,
    erase: bool,
    /// What the person said yes to.
    agreed: Vec<String>,
    /// Asking whether to interrupt the agents there.
    forcing: bool,
    stage: Stage,
    /// Answers to an older question are not heard.
    round: u64,
}

#[derive(Default)]
enum Stage {
    #[default]
    None,
    Looking,
    Plan(HostPlan),
    Running(HostJob),
    Failed(String),
}

impl Flow {
    pub(super) fn reset(&mut self) {
        *self = Self {
            round: self.round + 1,
            ..Self::default()
        };
    }

    pub(super) fn idle(&self) -> bool {
        matches!(self.stage, Stage::None)
    }
}

fn headline(p: &HostPlan, name: &str) -> String {
    match p.action.as_str() {
        "install" => format!("Install recur-host {} on {name}", p.version),
        "update" => format!("Update {name} from {} to {}", p.from, p.version),
        "start" => format!("Start recur-host {} on {name}", p.version),
        "uninstall" => format!("Take recur-host off {name}"),
        _ => format!("recur-host {} is already running on {name}", p.version),
    }
}

fn go_label(p: &HostPlan) -> &'static str {
    match p.action.as_str() {
        "install" => "Install and add",
        "update" => "Update",
        "start" => "Start and add",
        "uninstall" => "Uninstall",
        _ => "Add",
    }
}

/// The command a blocked plan names.
fn command(blocked: &str) -> Option<&str> {
    blocked.split_once("Run there: ").map(|(_, c)| c.trim())
}

impl SettingsView {
    fn flow(&mut self, at: At) -> &mut Flow {
        match at {
            At::Add => &mut self.machines.add,
            At::Page => &mut self.machines.page,
        }
    }

    /// What the flow's machine is called.
    fn flow_name(&self, id: &str, cx: &gpui_kit::App) -> String {
        let machines = &self.vcx.state.read(cx).machines;
        let m = machines.iter().find(|m| m.key == id);
        m.map_or_else(|| id.to_owned(), |m| m.name.clone())
    }

    /// Picks a job up that went on meanwhile.
    pub(super) fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let jobs = manager.host_jobs().await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                let is_machine = |id: &str| {
                    let machines = &this.vcx.state.read(cx).machines;
                    machines.iter().any(|m| m.key == id)
                };
                let going = jobs.into_iter().find(|j| !j.done && !is_machine(&j.id));
                if let Some(j) = going.filter(|_| this.machines.add.idle()) {
                    this.machines.add.id.clone_from(&j.id);
                    this.heard(At::Add, Some(j), cx);
                    this.watch_job(At::Add, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks what would change on a machine that is not here yet.
    pub fn look_at_host(&mut self, ssh: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.machines.way = super::machines::AddWay::Ssh;
        self.open_add_machine(window, cx);
        self.look(At::Add, ssh, false, cx);
    }

    /// Asks what would change there.
    pub(super) fn look(&mut self, at: At, id: &str, uninstall: bool, cx: &mut Context<Self>) {
        let id = id.trim().to_owned();
        if id.is_empty() {
            return;
        }
        let f = self.flow(at);
        let erase = f.erase;
        f.reset();
        (f.id, f.uninstall, f.stage) = (id.clone(), uninstall, Stage::Looking);
        f.erase = erase && uninstall;
        let (round, erase) = (f.round, f.erase);
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let planned = match uninstall {
                true => manager.plan_uninstall(&id, erase).await,
                false => manager.plan_host(&id).await,
            };
            let _ = this.update(cx, |this, cx| {
                let f = this.flow(at);
                if f.round != round {
                    return;
                }
                f.stage = match planned {
                    Ok(p) => Stage::Plan(p),
                    Err(e) => Stage::Failed(e.message),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Does what the person agreed to; with `force` also while agents work there.
    fn go(&mut self, at: At, force: bool, cx: &mut Context<Self>) {
        let f = self.flow(at);
        if let Stage::Plan(p) = &f.stage {
            f.agreed.clone_from(&p.changes);
        }
        f.forcing = false;
        f.round += 1;
        f.stage = Stage::Running(HostJob {
            step: "Starting".into(),
            ..HostJob::default()
        });
        let (id, agreed) = (f.id.clone(), f.agreed.clone());
        let (uninstall, erase, round) = (f.uninstall, f.erase, f.round);
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let started = match uninstall {
                true => manager.uninstall_host(&id, erase, force).await,
                false => manager.install_host(&id, &agreed, force).await,
            };
            let _ = this.update(cx, |this, cx| {
                let f = this.flow(at);
                if f.round != round {
                    return;
                }
                match started {
                    Ok(()) => this.watch_job(at, cx),
                    Err(e) => f.stage = Stage::Failed(e.message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn watch_job(&mut self, at: At, cx: &mut Context<Self>) {
        let f = self.flow(at);
        f.round += 1;
        let (id, round) = (f.id.clone(), f.round);
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let jobs = manager.host_jobs().await;
                let over = this.update(cx, |this, cx| {
                    if this.flow(at).round != round {
                        return true;
                    }
                    // The Manager may be out of reach for a while.
                    let Ok(jobs) = jobs else { return false };
                    this.heard(at, jobs.into_iter().find(|j| j.id == id), cx)
                });
                if over.unwrap_or(true) {
                    return;
                }
                cx.background_executor().timer(POLL).await;
            }
        })
        .detach();
    }

    /// Takes over what a job says. True once it is over.
    fn heard(&mut self, at: At, job: Option<HostJob>, cx: &mut Context<Self>) -> bool {
        let id = self.flow(at).id.clone();
        let Some(job) = job else {
            self.flow(at).reset();
            cx.notify();
            return true;
        };
        let over = job.done || !job.error.is_empty();
        if over {
            let (manager, id) = (self.vcx.services.manager.clone(), job.id.clone());
            // It is put away once it was seen.
            cx.background_spawn(async move {
                let _ = manager.cancel_host_job(&id).await;
            })
            .detach();
        }
        if job.done {
            let name = self.flow_name(&id, cx);
            let f = self.flow(at);
            let said = match (f.uninstall, at) {
                (true, _) => format!("recur-host was taken off {name}"),
                (false, At::Page) => format!("{name} is up to date"),
                (false, At::Add) => format!("{name} added"),
            };
            let gone = f.uninstall;
            f.reset();
            toast(ToastKind::Success, said, cx);
            if at == At::Add {
                self.field_rewrite("host-ssh", String::new());
                self.drop_form(super::modal::Form::AddMachine, cx);
            }
            if gone {
                self.close_machine(cx);
            }
            self.machines.detail = None;
            self.reload_machines(cx);
        } else if !job.error.is_empty() {
            self.flow(at).stage = Stage::Failed(job.error);
        } else {
            let f = self.flow(at);
            f.forcing &= job.busy;
            f.stage = Stage::Running(job);
        }
        cx.notify();
        over
    }

    /// Back to the start, whatever was going on.
    fn stop_flow(&mut self, at: At, cx: &mut Context<Self>) {
        let f = self.flow(at);
        let running = matches!(f.stage, Stage::Running(_)).then(|| f.id.clone());
        match running {
            Some(id) => {
                let manager = self.vcx.services.manager.clone();
                cx.spawn(async move |_, cx| {
                    let stop = manager.cancel_host_job(&id);
                    recur_view_core::call(cx, stop, "Could not cancel").await;
                })
                .detach();
            }
            None => f.reset(),
        }
        cx.notify();
    }

    // ---- what it looks like ----

    /// The steps of a flow that has begun.
    pub(super) fn flow_panel(&mut self, at: At, cx: &mut Context<Self>) -> Option<Div> {
        let t = tokens(cx);
        let f = self.flow(at);
        let (id, uninstall, erase, forcing) = (f.id.clone(), f.uninstall, f.erase, f.forcing);
        let stage = std::mem::take(&mut f.stage);
        let name = self.flow_name(&id, cx);
        let col = div().flex().flex_col().gap(px(10.)).w_full();
        // In the modal they end its footer, the first one rightmost.
        let buttons = || {
            let d = div().flex().gap(px(8.)).mt(px(2.));
            match at {
                At::Add => d.flex_row_reverse().items_center().mt(px(10.)),
                At::Page => d,
            }
        };
        let cancel = |label: &'static str, cx: &mut Context<Self>| {
            let sel = format!("btn:{label} host");
            tbtn_label(
                SharedString::from(format!("host-cancel:{at:?}")),
                label,
                false,
                cx,
            )
            .debug_selector(move || sel.clone())
            .on_click(cx.guarded_listener(move |this, _, _, cx| this.stop_flow(at, cx)))
        };
        let again = {
            let id = id.clone();
            move |label: &'static str, cx: &mut Context<Self>| {
                let sel = format!("btn:{label}");
                tbtn_label(
                    SharedString::from(format!("host-again:{at:?}")),
                    label,
                    false,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .on_click(
                    cx.guarded_listener(move |this, _, _, cx| this.look(at, &id, uninstall, cx)),
                )
            }
        };
        let panel = match &stage {
            Stage::None => None,
            Stage::Looking => Some(
                col.child(status_head(
                    Head::Muted,
                    format!("Connecting to {name} over ssh…"),
                    cx,
                ))
                .child(buttons().child(cancel("Cancel", cx))),
            ),
            Stage::Plan(p) => {
                let head = headline(p, &name);
                let sel = format!("host-plan={head}");
                let mut about = vec![span(p.system.clone())];
                if !p.system.is_empty() {
                    about.push(span(" · "));
                }
                about.push(span(format!("over ssh from {}", p.manager)));
                let mut col = col.child(
                    copy("host-plan", head, Some(about), cx).debug_selector(move || sel.clone()),
                );
                let mut list = div().flex().flex_col().gap(px(5.));
                for (i, c) in p.changes.iter().enumerate() {
                    let sel = format!("host-change={c}");
                    list = list.child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(9.))
                            .debug_selector(move || sel.clone())
                            .child(
                                div()
                                    .flex_none()
                                    .mt(px(7.))
                                    .size(px(4.))
                                    .rounded_full()
                                    .bg(hsla(t.faint)),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    text(c.clone())
                                        .id(SharedString::from(format!("host-change:{at:?}:{i}")))
                                        .size(12.5)
                                        .leading(1.45)
                                        .color(t.text)
                                        .break_anywhere(),
                                ),
                            ),
                    );
                }
                col = col.child(list);
                if !p.notes.is_empty() {
                    col = col.child(desc_text("host-notes", vec![span(p.notes.join(" "))], cx));
                }
                if !p.blocked.is_empty() {
                    let sel = format!("host-blocked={}", p.blocked);
                    col = col.child(
                        div().debug_selector(move || sel.clone()).child(
                            text(p.blocked.clone())
                                .id("host-blocked")
                                .size(12.)
                                .leading(1.45)
                                .color(t.coral)
                                .break_anywhere(),
                        ),
                    );
                }
                if uninstall {
                    let id = id.clone();
                    col = col.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(14.))
                            .child(copy(
                                "host-erase",
                                "Delete its data and worktrees too",
                                Some(vec![span("Anything not pushed is lost.")]),
                                cx,
                            ))
                            .child(
                                tog("tog-erase", "delete its data too", erase, false, cx).on_click(
                                    cx.guarded_listener(move |this, _, _, cx| {
                                        this.flow(at).erase = !erase;
                                        this.look(at, &id, true, cx);
                                    }),
                                ),
                            ),
                    );
                }
                let mut row = buttons();
                let label = go_label(p);
                if !p.blocked.is_empty() {
                    row = row.child(again("Look again", cx));
                    if let Some(c) = command(&p.blocked).map(str::to_owned) {
                        row = row.child(
                            tbtn_label("host-copy", "Copy command", false, cx)
                                .debug_selector(|| "btn:Copy command".into())
                                .on_click(cx.guarded_listener(move |_, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(c.clone()));
                                    toast(ToastKind::Success, "Copied", cx);
                                })),
                        );
                    }
                } else if uninstall {
                    row = row.child(
                        danger_btn("host-go", true, false, cx)
                            .debug_selector(|| "btn:Uninstall host".into())
                            .on_click(
                                cx.guarded_listener(move |this, _, _, cx| this.go(at, false, cx)),
                            )
                            .child(button_label(label, 12., weight::MEDIUM)),
                    );
                } else {
                    let sel = format!("btn:{label}");
                    let go = match at {
                        At::Add => super::modal::go_button("host-go", label, false, cx),
                        At::Page => tbtn_label("host-go", label, false, cx),
                    };
                    row = row.child(go.debug_selector(move || sel.clone()).on_click(
                        cx.guarded_listener(move |this, _, _, cx| this.go(at, false, cx)),
                    ));
                }
                Some(col.child(row.child(cancel("Cancel", cx))))
            }
            Stage::Running(j) => {
                let sel = format!("host-step={}", j.step);
                let mut col = col.child(
                    status_head(Head::Muted, format!("{name}: {}", j.step), cx)
                        .debug_selector(move || sel.clone()),
                );
                let mut row = buttons();
                if forcing {
                    col = col.child(desc_text(
                        "host-forcing",
                        vec![span(match uninstall {
                            true => "Agents running there are stopped.",
                            false => {
                                "Agents running there are interrupted and resume after the update."
                            }
                        })],
                        cx,
                    ));
                    row = row
                        .child(
                            danger_btn("host-force", true, false, cx)
                                .debug_selector(|| "btn:Interrupt them".into())
                                .on_click(
                                    cx.guarded_listener(move |this, _, _, cx| {
                                        this.go(at, true, cx)
                                    }),
                                )
                                .child(button_label("Interrupt them", 12., weight::MEDIUM)),
                        )
                        .child(
                            tbtn_label("host-wait", "Keep waiting", false, cx)
                                .debug_selector(|| "btn:Keep waiting".into())
                                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                                    this.flow(at).forcing = false;
                                    cx.notify();
                                })),
                        );
                } else {
                    if j.busy {
                        row = row.child(
                            tbtn_label("host-now", "Do it now…", false, cx)
                                .debug_selector(|| "btn:Do it now".into())
                                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                                    this.flow(at).forcing = true;
                                    cx.notify();
                                })),
                        );
                    }
                    row = row.child(cancel("Cancel", cx));
                }
                Some(col.child(row))
            }
            Stage::Failed(e) => {
                let (said, next) = e.split_once("\n\n").unwrap_or((e, ""));
                let sel = format!("host-error={said}");
                let mut col = col.child(crate::style::title(name.clone(), cx)).child(
                    div().debug_selector(move || sel.clone()).child(
                        text(said.to_owned())
                            .id(SharedString::from(format!("host-error:{at:?}")))
                            .mono()
                            .size(11.5)
                            .leading(1.45)
                            .color(t.coral)
                            .break_anywhere(),
                    ),
                );
                if !next.is_empty() {
                    let sel = format!("host-next={next}");
                    col = col.child(
                        div().debug_selector(move || sel.clone()).child(
                            text(next.to_owned())
                                .id(SharedString::from(format!("host-next:{at:?}")))
                                .size(12.5)
                                .leading(1.45)
                                .color(t.text)
                                .break_anywhere(),
                        ),
                    );
                }
                Some(
                    col.child(
                        buttons()
                            .child(again("Try again", cx))
                            .child(cancel("Close", cx)),
                    ),
                )
            }
        };
        // Nothing replaced it meanwhile.
        self.flow(at).stage = stage;
        panel
    }

    pub(super) fn flow_running(&mut self, at: At) -> bool {
        matches!(self.flow(at).stage, Stage::Running(_))
    }

    pub(super) fn flow_reset(&mut self, at: At) {
        self.flow(at).reset();
    }

    /// What the add flow is doing, for the list while the modal is closed.
    pub(super) fn add_status(&self, cx: &gpui_kit::App) -> Option<String> {
        let f = &self.machines.add;
        let name = self.flow_name(&f.id, cx);
        match &f.stage {
            Stage::Running(j) => Some(format!("{name}: {}", j.step)),
            Stage::Failed(_) => Some(format!("Could not add {name}")),
            _ => None,
        }
    }

    /// What a machine runs, and the way to another version.
    pub(super) fn version_row(&mut self, m: &Machine, cx: &mut Context<Self>) -> Option<Row> {
        let note = self.version_of(m, cx);
        let updating = self.machines.page.id == m.key && !self.machines.page.uninstall;
        if let Some(panel) = updating.then(|| self.flow_panel(At::Page, cx)).flatten() {
            return Some(Row::stack().id("version").child(panel));
        }
        if m.app.is_empty() && note.is_none() && !m.refused_version() {
            return None;
        }
        let said = match &note {
            Some(n) => n.text.clone(),
            None if m.refused_version() => "It can be updated over ssh.".to_owned(),
            None => "Same version as this app.".to_owned(),
        };
        let title = match m.app.is_empty() {
            true => "Recur".to_owned(),
            false => format!("Recur {}", m.app),
        };
        let sel = format!("version={said}");
        let mut row = Row::new().id("version").child(
            copy("version", title, Some(vec![span(said)]), cx).debug_selector(move || sel.clone()),
        );
        let can = note.as_ref().is_some_and(|n| n.update) || m.refused_version();
        if can && !m.ssh.is_empty() {
            let key = m.key.clone();
            row = row.child(
                ctrl().child(
                    tbtn_label("host-update", "Update…", false, cx)
                        .debug_selector(|| "btn:Update host".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.look(At::Page, &key, false, cx)
                        })),
                ),
            );
        }
        Some(row)
    }

    pub(super) fn version_of(&self, m: &Machine, cx: &gpui_kit::App) -> Option<VersionNote> {
        let here = self.machines.app();
        let machines = &self.vcx.state.read(cx).machines;
        m.version_note(&here, machines.iter().find(|x| x.key == m.via))
    }

    /// Takes the host off a machine.
    pub(super) fn uninstall_row(&mut self, m: &Machine, cx: &mut Context<Self>) -> Option<Row> {
        if m.manager || m.ssh.is_empty() || m.dialed {
            return None;
        }
        let going = self.machines.page.id == m.key && self.machines.page.uninstall;
        if let Some(panel) = going.then(|| self.flow_panel(At::Page, cx)).flatten() {
            return Some(Row::stack().danger().id("uninstall").child(panel));
        }
        let key = m.key.clone();
        Some(
            Row::new()
                .danger()
                .id("uninstall")
                .child(copy(
                    "uninstall",
                    "Uninstall Recur there",
                    Some(vec![
                        span("Stops and removes "),
                        code("recur-host", cx),
                        span(". You see what gets removed and what stays before anything changes."),
                    ]),
                    cx,
                ))
                .child(
                    ctrl().child(
                        danger_btn("uninstall", false, false, cx)
                            .debug_selector(|| "btn:Uninstall".into())
                            .on_click(cx.guarded_listener(move |this, _, _, cx| {
                                this.look(At::Page, &key, true, cx)
                            }))
                            .child(button_label("Uninstall…", 12., weight::MEDIUM)),
                    ),
                ),
        )
    }

    /// What was going on with a machine goes on showing on its page.
    pub(super) fn open_flow(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.machines.page.id != key {
            self.machines.page.reset();
            let (manager, key) = (self.vcx.services.manager.clone(), key.to_owned());
            cx.spawn(async move |this, cx| {
                let jobs = manager.host_jobs().await.unwrap_or_default();
                let Some(j) = jobs.into_iter().find(|j| j.id == key && !j.done) else {
                    return;
                };
                let _ = this.update(cx, |this, cx| {
                    if this.machines.page.idle() && this.machines.open == key {
                        this.machines.page.id = key;
                        this.heard(At::Page, Some(j), cx);
                        this.watch_job(At::Page, cx);
                    }
                });
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_plan_names_its_command() {
        let b = "git missing. Run there: sudo sh -c 'apt-get install git'";
        assert_eq!(command(b), Some("sudo sh -c 'apt-get install git'"));
        assert_eq!(command("Install there first: git"), None);
    }
}
