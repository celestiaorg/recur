//! The Manager: which one this window uses, whether it may run things here, and the saves it
//! keeps.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use recur_services::api::{KeptSaves, PlaceConflict, SavesOverview};
use recur_services::machines::{Machine, MachineState, Manager};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::style::button_label;
use recur_ui::text::{Text, TextStyled, span, text};
use recur_ui::widgets::{ToastKind, settings_group};
use recur_view_core::toast;

use super::machines::{ROWS, ago, dot, now_ms, state_why};
use super::modal::{Form, Parts, body, cancel_button, foot, go_button, labeled};
use crate::field::FieldOpts;
use crate::style::{
    Head, InpStyle, Row, code, copy, ctrl, danger_btn, desc, field_msg, inp, rows, status_head,
    tbtn_label, tog, tokens,
};
use crate::view::SettingsView;

/// Workspaces shown of those with saves.
const MAX_KEPT: usize = 20;

#[derive(Default)]
pub(crate) struct ManagerPane {
    /// It may run things here: never unless the person says so.
    offer: bool,
    /// Pairing with a machine not here yet, by address and code.
    adding: bool,
    joining: bool,
    pub error: String,
    leaving: bool,
    saves: Option<SavesOverview>,
    showing: bool,
    deleting: String,
    conflicts: Vec<PlaceConflict>,
}

/// "820 KB", "1.2 GB".
fn size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    match b {
        b if b < 1e6 => format!("{:.0} KB", (b / 1e3).ceil()),
        b if b < 1e9 => format!("{:.0} MB", b / 1e6),
        b => format!("{:.1} GB", b / 1e9),
    }
}

/// How a machine's connection is, in a word or two.
fn state_word(m: &Machine) -> &'static str {
    match &m.state {
        MachineState::Connected => "connected",
        MachineState::Connecting => "connecting…",
        MachineState::Offline(_) => "offline",
        MachineState::Refused(_) => "refused this machine",
    }
}

impl SettingsView {
    fn name_of(&self, key: &str, cx: &gpui_kit::App) -> String {
        let machines = &self.vcx.state.read(cx).machines;
        let m = machines.iter().find(|m| m.key == key);
        m.map_or_else(|| "this machine".to_owned(), |m| m.name.clone())
    }

    /// Reads what the Manager keeps and where machines disagree.
    pub(crate) fn refresh_manager(&mut self, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let saves = manager.saves_overview().await.ok();
            let conflicts = manager.list_conflicts().await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.machines.manager;
                if m.saves != saves || m.conflicts != conflicts {
                    (m.saves, m.conflicts) = (saves, conflicts);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn manager_group(
        &mut self,
        machines: &[Machine],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let manager = self.vcx.services.machines.manager();
        let list = match manager.and_then(|m| {
            let machine = machines.iter().find(|x| x.key == m.key)?.clone();
            Some((m, machine))
        }) {
            Some((m, machine)) => vec![
                self.manager_row(&machine, cx),
                self.offer_row(&m, &machine, cx),
            ],
            None => vec![
                Row::new()
                    .child(copy(
                        "manager",
                        "This machine is the Manager",
                        Some(vec![span(
                            "The Manager tracks your machines. Use an always-on machine instead, so devices pair once and stay connected while this machine sleeps.",
                        )]),
                        cx,
                    ))
                    .child(
                        ctrl().child(
                            tbtn_label("manager-choose", "Use another…", false, cx)
                                .debug_selector(|| "btn:Use another Manager".into())
                                .on_click(cx.guarded_listener(|this, _, window, cx| {
                                    this.choose_manager(window, cx)
                                })),
                        ),
                    ),
            ],
        };
        settings_group("grp-manager", "Manager")
            .child(rows(ROWS, list, window, cx))
            .into_any_element()
    }

    /// The machines this app is paired with that could be its Manager.
    fn could_manage(&self, cx: &gpui_kit::App) -> Vec<Machine> {
        let machines = &self.vcx.state.read(cx).machines;
        let could = |m: &&Machine| m.via.is_empty() && !m.dialed && !m.sandbox && !m.manager;
        machines.iter().filter(could).cloned().collect()
    }

    /// Asks which machine is to be the Manager.
    pub fn choose_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let adding = self.could_manage(cx).is_empty();
        let m = &mut self.machines.manager;
        m.offer = false;
        m.error.clear();
        m.adding = false;
        self.open_form(Form::Manager, cx);
        if adding {
            self.add_new_manager(window, cx);
        }
    }

    fn add_new_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let m = &mut self.machines.manager;
        m.adding = true;
        m.error.clear();
        let field = self.field("manager-target", FieldOpts::default(), window, cx);
        window.focus(&gpui_kit::Focusable::focus_handle(field.read(cx), cx), cx);
        cx.notify();
    }

    pub(super) fn forget_manager_form(&mut self) {
        let m = &mut self.machines.manager;
        m.offer = false;
        m.adding = false;
        m.error.clear();
    }

    /// Shows what saves there are.
    pub fn show_saves(&mut self, cx: &mut Context<Self>) {
        self.machines.manager.showing = true;
        cx.notify();
    }

    fn manager_row(&mut self, m: &Machine, cx: &mut Context<Self>) -> Row {
        let t = tokens(cx);
        let state = state_word(m);
        let mut about = div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(dot(m, false, cx))
                    .child(crate::style::title(m.name.clone(), cx)),
            )
            .child(desc(
                "manager:desc",
                vec![
                    span(m.target.clone()).mono().size(11.5),
                    span(format!(" · {state}")),
                    span(match self.version_of(m, cx) {
                        Some(_) => format!(" · Recur {}", m.app),
                        None => String::new(),
                    }),
                ],
                cx,
            ));
        if let Some(why) = state_why(m) {
            let sel = format!("machine-why={why}");
            about = about.child(
                div().mt(px(4.)).debug_selector(move || sel.clone()).child(
                    text(match m.state {
                        MachineState::Offline(_) => {
                            format!("{why}. Work on this machine is not affected.")
                        }
                        _ => why.to_string(),
                    })
                    .id("manager:why")
                    .size(12.)
                    .leading(1.4)
                    .color(t.muted),
                ),
            );
        }
        let (retry, page, name) = (m.key.clone(), m.key.clone(), m.name.clone());
        let sel = format!("btn:Open {name}");
        let controls = if self.machines.manager.leaving {
            about = about.child(desc(
                "manager:leaving",
                vec![span(format!(
                    "Its machines disappear from the sidebar, and {name} can no longer run work here. Nothing is deleted.",
                ))],
                cx,
            ));
            ctrl()
                .gap(px(8.))
                .child(
                    danger_btn("leave-yes", true, false, cx)
                        .debug_selector(|| "btn:Yes, leave".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| this.leave_manager(cx)))
                        .child(button_label("Leave", 12., weight::MEDIUM)),
                )
                .child(
                    tbtn_label("leave-no", "Cancel", false, cx)
                        .debug_selector(|| "btn:Cancel leave".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.manager.leaving = false;
                            cx.notify();
                        })),
                )
        } else {
            ctrl()
                .gap(px(8.))
                .when(matches!(m.state, MachineState::Offline(_)), |d| {
                    d.child(
                        tbtn_label("manager-retry", "Retry", false, cx)
                            .debug_selector(|| "btn:Retry".into())
                            .on_click(cx.guarded_listener(move |this, _, _, _| {
                                this.vcx.services.machines.retry(&retry)
                            })),
                    )
                })
                .child(
                    tbtn_label("manager-open", "Settings", false, cx)
                        .debug_selector(move || sel.clone())
                        .aria_label(format!("Settings of {name}"))
                        .on_click(cx.guarded_listener(move |this, _, window, cx| {
                            this.open_machine(&page, window, cx)
                        })),
                )
                .child(
                    tbtn_label("manager-leave", "Leave", false, cx)
                        .debug_selector(|| "btn:Leave Manager".into())
                        .aria_label(format!("Leave {name}"))
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.manager.leaving = true;
                            cx.notify();
                        })),
                )
        };
        Row::new().id("manager").child(about).child(controls)
    }

    /// What the person is asked, in so many words.
    fn offer_copy(name: &str) -> String {
        format!(
            "Lets {name} start chats, run commands and read files on this machine while Recur is open. This machine connects out to {name}, so no inbound ports are needed.",
        )
    }

    fn offer_row(&mut self, m: &Manager, machine: &Machine, cx: &mut Context<Self>) -> Row {
        let on = m.offer;
        let mut about = copy(
            "manager-offer",
            "Run work on this machine",
            Some(vec![span(Self::offer_copy(&machine.name))]),
            cx,
        );
        if on {
            let head = match &m.offered {
                MachineState::Connected => status_head(Head::Ok, "Connected", cx),
                MachineState::Connecting => status_head(Head::Muted, "Connecting…", cx),
                MachineState::Offline(_) => status_head(Head::Bad, "Not connected", cx),
                MachineState::Refused(_) => status_head(Head::Bad, "Refused", cx),
            };
            about = about.child(div().mt(px(10.)).child(head));
            if let MachineState::Offline(e) | MachineState::Refused(e) = &m.offered
                && machine.connected()
            {
                let sel = format!("offer-why={e}");
                about = about.child(
                    field_msg("manager-offer-why", e, None, cx).debug_selector(move || sel.clone()),
                );
            }
        }
        Row::new().child(about).child(ctrl().child(
            tog("tog-offer", "run things on this machine", on, false, cx).on_click(
                cx.guarded_listener(move |this, _, _, cx| {
                    let machines = this.vcx.services.machines.clone();
                    cx.spawn(async move |this, cx| {
                        let set = machines.set_offer(!on);
                        recur_view_core::call(cx, set, "Could not change that").await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }),
            ),
        ))
    }

    /// The modal that chooses another machine as the Manager: one this app is paired with, or a
    /// new one by address and code.
    pub(super) fn manager_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        if !self.machines.manager.adding {
            return self.pick_manager_parts(window, cx);
        }
        let t = tokens(cx);
        let target = self.field("manager-target", FieldOpts::default(), window, cx);
        let pairing = self.field("manager-code", FieldOpts::default(), window, cx);
        let busy = self.machines.manager.joining;
        let typed = self.field_value("manager-target", cx);
        // An address needs a code beside it; a link holds one.
        let address = typed.contains("://") && !typed.contains('#');
        let empty = typed.trim().is_empty()
            || (address && self.field_value("manager-code", cx).trim().is_empty());
        let off = busy || empty;
        let addr = inp(
            &target,
            &"https://recur.build/pair/#pair=…".into(),
            InpStyle::BASE,
            window,
            cx,
        );
        let code_inp = inp(&pairing, &"ABCD-EFGH".into(), InpStyle::BASE, window, cx);
        let body = body()
            .child(
                Text::from_spans(vec![
                    span("Use an always-on machine running Recur or "),
                    code("recur host", cx),
                    span(". Get its pairing link there under Settings > Machines > Pair a desktop, or run "),
                    code("recur host pair", cx),
                    span(". An ssh:// or ws:// address with a pairing code also works."),
                ])
                .size(12.)
                .leading(1.45)
                .color(t.muted),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .min_w_0()
                    .child(labeled("Pairing link", "inp:Manager address", addr, cx).flex_1())
                    .when(address, |d| {
                        d.child(
                            labeled("Pairing code", "inp:Manager code", code_inp, cx)
                                .w(px(140.))
                                .flex_none(),
                        )
                    }),
            )
            .children(self.manager_error(cx))
            .child(self.join_offer(cx));
        let body = body.capture_key_down(cx.guarded_listener(
            move |this, e: &gpui_kit::KeyDownEvent, _, cx| {
                if e.keystroke.key == "enter" && !off {
                    this.join_manager(cx);
                }
            },
        ));
        let go = go_button(
            "manager-join",
            if busy { "Pairing…" } else { "Use as Manager" },
            off,
            cx,
        )
        .debug_selector(|| "btn:Use as Manager".into())
        .when(!off, |d| {
            d.on_click(cx.guarded_listener(|this, _, _, cx| this.join_manager(cx)))
        });
        let back = (!self.could_manage(cx).is_empty()).then(|| {
            tbtn_label("manager-back", "Back", false, cx)
                .debug_selector(|| "btn:Back to paired machines".into())
                .on_click(cx.guarded_listener(|this, _, _, cx| {
                    let m = &mut this.machines.manager;
                    m.adding = false;
                    m.error.clear();
                    cx.notify();
                }))
                .into_any_element()
        });
        Parts {
            title: "Use another Manager".to_owned(),
            body,
            foot: Some(foot(
                vec![go.into_any_element(), cancel_button(cx).into_any_element()],
                back,
            )),
        }
    }

    /// The machines this app is paired with, each to use as it is, and the way to add another.
    fn pick_manager_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        let t = tokens(cx);
        let busy = self.machines.manager.joining;
        let list = self
            .could_manage(cx)
            .iter()
            .map(|m| self.pick_row(m, busy, cx))
            .collect();
        let body = body()
            .child(
                text("Pick an always-on machine. Devices pair with it once and see all of its machines.")
                    .size(12.)
                    .leading(1.45)
                    .color(t.muted),
            )
            .child(rows(ROWS, list, window, cx))
            .children(self.manager_error(cx))
            .child(self.join_offer(cx));
        let add = tbtn_label("manager-add-new", "Add a new machine…", false, cx)
            .debug_selector(|| "btn:Add a new machine".into())
            .on_click(cx.guarded_listener(|this, _, window, cx| this.add_new_manager(window, cx)));
        Parts {
            title: "Use another Manager".to_owned(),
            body,
            foot: Some(foot(
                vec![cancel_button(cx).into_any_element()],
                Some(add.into_any_element()),
            )),
        }
    }

    /// A paired machine: Use while it is connected, else why not.
    fn pick_row(&mut self, m: &Machine, busy: bool, cx: &mut Context<Self>) -> Row {
        let t = tokens(cx);
        let ready = m.connected() && !busy;
        let mut about = div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(dot(m, false, cx))
                    .child(crate::style::title(m.name.clone(), cx)),
            )
            .child(desc(
                SharedString::from(format!("manager-pick:{}:desc", m.key)),
                vec![
                    span(m.target.clone()).mono().size(11.5),
                    span(format!(" · {}", state_word(m))),
                ],
                cx,
            ));
        if let Some(why) = state_why(m) {
            let why = format!("{why}. It can be the Manager once it is connected.");
            let sel = format!("pick-why={why}");
            about = about.child(
                div().mt(px(4.)).debug_selector(move || sel.clone()).child(
                    text(why)
                        .id(SharedString::from(format!("manager-pick:{}:why", m.key)))
                        .size(12.)
                        .leading(1.4)
                        .color(t.muted),
                ),
            );
        }
        let (key, name) = (m.key.clone(), m.name.clone());
        let sel = format!("btn:Use {name}");
        let pick = tbtn_label(
            SharedString::from(format!("manager-use-{key}")),
            "Use",
            !ready,
            cx,
        )
        .debug_selector(move || sel.clone())
        .aria_label(format!("Use {name} as the Manager"))
        .when(!ready, |b| b.opacity(0.45))
        .when(ready, |b| {
            b.on_click(cx.guarded_listener(move |this, _, _, cx| this.use_paired(&key, cx)))
        });
        Row::new()
            .id(SharedString::from(format!("manager-pick:{name}")))
            .child(about)
            .child(ctrl().child(pick))
    }

    fn manager_error(&self, cx: &gpui_kit::App) -> Option<Div> {
        let e = self.machines.manager.error.clone();
        if e.is_empty() {
            return None;
        }
        let sel = format!("manager-error={e}");
        Some(field_msg("manager-error", &e, Some(false), cx).debug_selector(move || sel.clone()))
    }

    /// Whether the Manager may run things here, asked before it is chosen.
    fn join_offer(&self, cx: &mut Context<Self>) -> Div {
        let offer = self.machines.manager.offer;
        div()
            .flex()
            .items_start()
            .gap(px(14.))
            .pt(px(4.))
            .w_full()
            .child(copy(
                "manager-join-offer",
                "Run work on this machine",
                Some(vec![span(
                    "Lets the Manager start chats, run commands and read files on this machine while Recur is open. You can change this later.",
                )]),
                cx,
            ))
            .child(
                ctrl().child(
                    tog(
                        "tog-join-offer",
                        "let it run things on this machine",
                        offer,
                        false,
                        cx,
                    )
                    .on_click(cx.guarded_listener(|this, _, _, cx| {
                        let m = &mut this.machines.manager;
                        m.offer = !m.offer;
                        cx.notify();
                    })),
                ),
            )
    }

    fn join_manager(&mut self, cx: &mut Context<Self>) {
        let target = self.field_value("manager-target", cx).trim().to_string();
        let pairing = self.field_value("manager-code", cx).trim().to_string();
        let Some(offer) = self.start_joining(cx) else {
            return;
        };
        let machines = self.vcx.services.machines.clone();
        cx.spawn(async move |this, cx| {
            let res = machines.set_manager(&target, &pairing, offer).await;
            let _ = this.update(cx, |this, cx| this.joined(res, cx));
        })
        .detach();
    }

    fn use_paired(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(offer) = self.start_joining(cx) else {
            return;
        };
        let (machines, key) = (self.vcx.services.machines.clone(), key.to_owned());
        cx.spawn(async move |this, cx| {
            let res = machines.use_as_manager(&key, offer).await;
            let _ = this.update(cx, |this, cx| this.joined(res, cx));
        })
        .detach();
    }

    /// Whether it may run things here, unless a choice is already on its way.
    fn start_joining(&mut self, cx: &mut Context<Self>) -> Option<bool> {
        let m = &mut self.machines.manager;
        if m.joining {
            return None;
        }
        m.joining = true;
        m.error.clear();
        cx.notify();
        Some(m.offer)
    }

    fn joined(&mut self, res: recur_services::Result<Machine>, cx: &mut Context<Self>) {
        self.machines.manager.joining = false;
        match res {
            Ok(machine) => {
                self.drop_form(Form::Manager, cx);
                self.field_rewrite("manager-target", String::new());
                self.field_rewrite("manager-code", String::new());
                let done = format!("{} manages your machines", machine.name);
                toast(ToastKind::Success, done, cx);
                self.reload_machines(cx);
                self.refresh_manager(cx);
            }
            Err(e) => self.machines.manager.error = e.message,
        }
        cx.notify();
    }

    fn leave_manager(&mut self, cx: &mut Context<Self>) {
        self.machines.manager.leaving = false;
        let machines = self.vcx.services.machines.clone();
        cx.spawn(async move |this, cx| {
            let left = machines.leave_manager();
            recur_view_core::call(cx, left, "Could not leave the Manager").await;
            let _ = this.update(cx, |this, cx| {
                this.reload_machines(cx);
                this.refresh_manager(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// The workspaces that more than one machine lists.
    pub(crate) fn conflict_rows(&mut self, cx: &mut Context<Self>) -> Vec<Row> {
        let conflicts = self.machines.manager.conflicts.clone();
        let mut out = Vec::new();
        for c in conflicts {
            let (has, claims) = (
                match c.machine.as_str() {
                    "" => "This machine".to_owned(),
                    key => self.name_of(key, cx),
                },
                self.name_of(&c.claimant, cx),
            );
            let title = match c.title.as_str() {
                "" => c.workspace_id.clone(),
                t => t.to_owned(),
            };
            let mut row = Row::new().id(format!("conflict:{}", c.workspace_id)).child(copy(
                &format!("conflict:{}", c.workspace_id),
                format!("“{title}” is on two machines"),
                Some(vec![span(format!(
                    "You see the copy on {has}. The copy on {claims} is hidden. Choose one; the other keeps running until you stop it there.",
                ))]),
                cx,
            ));
            if !c.machine.is_empty() {
                let mut choices = ctrl().gap(px(8.));
                for (verb, name, key) in [("Keep", has, &c.machine), ("Use", claims, &c.claimant)] {
                    let label = format!("{verb} {name}'s");
                    let sel = format!("btn:{label}");
                    let (id, key) = (c.workspace_id.clone(), key.clone());
                    choices = choices.child(
                        tbtn_label(
                            SharedString::from(format!("conflict:{id}:{key}")),
                            label,
                            false,
                            cx,
                        )
                        .debug_selector(move || sel.clone())
                        .on_click(cx.guarded_listener(
                            move |this, _, _, cx| {
                                let manager = this.vcx.services.manager.clone();
                                let (id, key) = (id.clone(), key.clone());
                                cx.spawn(async move |this, cx| {
                                    let set = manager.resolve_conflict(&id, &key);
                                    recur_view_core::call(cx, set, "Could not change that").await;
                                    let _ = this.update(cx, |this, cx| this.refresh_manager(cx));
                                })
                                .detach();
                            },
                        )),
                    );
                }
                row = row.child(choices);
            }
            out.push(row);
        }
        out
    }

    // ---- saves ----

    /// The saves the Manager keeps; nothing while there are none and nobody to take them of.
    pub(crate) fn saves_group(
        &mut self,
        machines: &[Machine],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let o = self.machines.manager.saves.clone()?;
        if machines.is_empty() && o.workspaces.is_empty() {
            return None;
        }
        let manager = self.vcx.services.machines.manager();
        let keeper = match &manager {
            Some(m) => self.name_of(&m.key, cx),
            None => "this machine".to_owned(),
        };
        let n = o.workspaces.len();
        let said = match n {
            0 => "No backups yet.".to_owned(),
            1 => format!("{} for 1 workspace.", size(o.bytes)),
            n => format!("{} for {n} workspaces.", size(o.bytes)),
        };
        let showing = self.machines.manager.showing;
        let mut first = Row::new().child(copy(
            "saves",
            format!("Stored on {keeper}"),
            Some(vec![span(said)]),
            cx,
        ));
        if n > 0 {
            first = first.child(
                ctrl().child(
                    tbtn_label(
                        "saves-show",
                        if showing { "Hide" } else { "Show" },
                        false,
                        cx,
                    )
                    .debug_selector(|| "btn:Show saves".into())
                    .on_click(cx.guarded_listener(|this, _, _, cx| {
                        let m = &mut this.machines.manager;
                        m.showing = !m.showing;
                        cx.notify();
                    })),
                ),
            );
        }
        let mut list = vec![first];
        if showing {
            let mut kept = o.workspaces.clone();
            kept.sort_by_key(|k| (!k.gone, std::cmp::Reverse(k.bytes)));
            for k in kept.iter().take(MAX_KEPT) {
                list.push(self.kept_row(k, cx));
            }
            if n > MAX_KEPT {
                list.push(Row::new().child(desc(
                    "saves-more",
                    vec![span(format!("And {} smaller ones.", n - MAX_KEPT))],
                    cx,
                )));
            }
        }
        let own = o.own;
        list.push(
            Row::new()
                .child(copy(
                    "saves-own",
                    format!("Back up {keeper} too"),
                    Some(vec![span(
                        "Off by default, since a backup on the same disk is lost with it. Other machines' workspaces are backed up unless turned off on their page.",
                    )]),
                    cx,
                ))
                .child(ctrl().child(
                    tog("tog-saves-own", "back up its own workspaces", own, false, cx).on_click(
                        cx.guarded_listener(move |this, _, _, cx| {
                            this.set_saving(String::new(), !own, cx)
                        }),
                    ),
                )),
        );
        Some(
            settings_group("grp-saves", "Backups")
                .blurb("After each turn, Recur backs up a workspace's chats, plan and code (committed or not). While its machine is asleep or offline you can still read the workspace, and if the machine is lost you can continue on another. Secrets and ignored files are never copied.")
                .child(rows(ROWS, list, window, cx))
                .into_any_element(),
        )
    }

    fn kept_row(&mut self, k: &KeptSaves, cx: &mut Context<Self>) -> Row {
        let title = match k.title.as_str() {
            "" => k.workspace_id.clone(),
            t => t.to_owned(),
        };
        let from = self.name_of(&k.machine, cx);
        let when = match k.saved_at {
            0 => String::new(),
            at => format!(" · backed up {}", ago(at, now_ms())),
        };
        let gone = if k.gone {
            format!(" · deleted on {from}")
        } else {
            format!(" · from {from}")
        };
        let asking = self.machines.manager.deleting == k.workspace_id;
        let id = k.workspace_id.clone();
        let line = match asking {
            true if k.gone => {
                "No machine has this workspace any more, so this is the last copy.".to_owned()
            }
            true => format!("Backed up again after its next turn on {from}."),
            false => format!("{}{when}{gone}", size(k.bytes)),
        };
        let controls = if asking {
            ctrl()
                .gap(px(8.))
                .child(
                    danger_btn(SharedString::from(format!("del:{id}")), true, false, cx)
                        .debug_selector(|| "btn:Yes, delete saves".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.delete_saves(id.clone(), cx)
                        }))
                        .child(button_label("Delete", 12., weight::MEDIUM)),
                )
                .child(
                    tbtn_label("del-no", "Cancel", false, cx)
                        .debug_selector(|| "btn:Cancel delete saves".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.manager.deleting.clear();
                            cx.notify();
                        })),
                )
        } else {
            let sel = format!("btn:Delete saves of {title}");
            // Nothing lists it: it goes on from its save, or not at all.
            let lost = self.vcx.state.read(cx).workspace(&id).is_none();
            let lost = lost.then(|| {
                let (state, id) = (self.vcx.state.clone(), id.clone());
                let sel = format!("btn:Continue {title}");
                tbtn_label(
                    SharedString::from(format!("continue:{id}")),
                    "Continue on…",
                    false,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .aria_label(format!("Continue {title} from its backup"))
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.open_recover(&id, cx)))
            });
            ctrl().gap(px(8.)).children(lost).child(
                tbtn_label(
                    SharedString::from(format!("del-ask:{id}")),
                    "Delete",
                    false,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .aria_label(format!("Delete the backup of {title}"))
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    this.machines.manager.deleting.clone_from(&id);
                    cx.notify();
                })),
            )
        };
        Row::new()
            .id(format!("saved:{title}"))
            .child(copy(
                &format!("saved:{}", k.workspace_id),
                title,
                Some(vec![span(line)]),
                cx,
            ))
            .child(controls)
    }

    fn delete_saves(&mut self, id: String, cx: &mut Context<Self>) {
        self.machines.manager.deleting.clear();
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let gone = manager.delete_saves(&id);
            recur_view_core::call(cx, gone, "Could not delete the backup").await;
            let _ = this.update(cx, |this, cx| this.refresh_manager(cx));
        })
        .detach();
        cx.notify();
    }

    fn set_saving(&mut self, key: String, on: bool, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let set = manager.set_saving(&key, on);
            recur_view_core::call(cx, set, "Could not change that").await;
            let _ = this.update(cx, |this, cx| this.refresh_manager(cx));
        })
        .detach();
    }

    /// Whether saves are kept of a machine, on its page.
    pub(crate) fn saving_row(&mut self, m: &Machine, cx: &mut Context<Self>) -> Option<Row> {
        let o = self.machines.manager.saves.as_ref()?;
        // Saves are the Manager's, of the machines it has; this window's own are its own.
        let managed = self.vcx.services.machines.manager();
        if m.manager || (managed.is_some() && m.via.is_empty()) {
            return None;
        }
        let on = !o.off.contains(&m.key);
        let key = m.key.clone();
        Some(
            Row::new()
                .child(copy(
                    "machine-saves",
                    "Back up workspaces",
                    Some(vec![span(
                        "Backs up its workspaces after each turn, so you can read them while it is offline. Agents there never wait on backups.",
                    )]),
                    cx,
                ))
                .child(ctrl().child(
                    tog("tog-machine-saves", "back up its workspaces", on, false, cx).on_click(
                        cx.guarded_listener(move |this, _, _, cx| {
                            this.set_saving(key.clone(), !on, cx)
                        }),
                    ),
                )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(1), "1 KB");
        assert_eq!(size(820_400), "821 KB");
        assert_eq!(size(14_000_000), "14 MB");
        assert_eq!(size(1_230_000_000), "1.2 GB");
    }
}
