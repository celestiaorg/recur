//! The modal the Machines and Sandboxes pages open their forms in: Add a machine, choosing the
//! Manager, a sandbox provider, and a sandbox profile. Its title and body are the Settings
//! view's, so what runs in a form (an install over ssh) goes on when the modal is closed.

use gpui_kit::base::input::Escape;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Render, StatefulInteractiveElement,
    Styled, WeakEntity, Window, div, px,
};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::shadow::with_shadow;
use recur_ui::style::{
    MODAL_SHADOW, Tbtn, TbtnSize, button_label, modal_panel, modal_scrim_centered, nt_esc_hint,
    primary_button, tbtn,
};
use recur_ui::text::{TextStyled, text};

use super::hosts::At;
use super::machines::AddWay;
use crate::field::FieldOpts;
use crate::style::{InpStyle, field_msg, inp, tokens};
use crate::view::SettingsView;

/// What the modal holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    AddMachine,
    Manager,
    /// A sandbox provider: the vendors to add one of, or one's form.
    Place,
    Profile,
    Policy,
}

impl Form {
    fn width(self) -> f32 {
        match self {
            Form::Profile => 640.,
            _ => 520.,
        }
    }
}

pub(crate) struct FormModal {
    settings: WeakEntity<SettingsView>,
    form: Form,
    focus: FocusHandle,
    hover_x: bool,
}

impl Focusable for FormModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// A form's parts: its title, body and footer (none while something runs).
pub(super) struct Parts {
    pub title: String,
    pub body: Div,
    pub foot: Option<Div>,
}

/// The padded column a form's body is.
pub(super) fn body() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .pt(px(6.))
        .px(px(16.))
        .pb(px(4.))
        .min_w_0()
}

/// A footer: `buttons` from the right, the first rightmost; `left` alone at the left.
pub(crate) fn foot(buttons: Vec<AnyElement>, left: Option<AnyElement>) -> Div {
    div()
        .flex()
        .flex_none()
        .flex_row_reverse()
        .items_center()
        .gap(px(8.))
        .pt(px(14.))
        .px(px(16.))
        .pb(px(16.))
        .children(buttons)
        .children(left.map(|l| div().mr_auto().child(l)))
}

/// The footer's main button, the size of the `tbtn`s beside it.
pub(crate) fn go_button(
    id: &'static str,
    label: impl Into<gpui_kit::SharedString>,
    off: bool,
    cx: &App,
) -> gpui_kit::Stateful<Div> {
    let t = tokens(cx);
    let size = recur_ui::style::TbtnSize::BASE;
    primary_button(id, off.then_some(t.pane), cx)
        .ml(px(0.))
        .h(px(size.height))
        .px(px(size.pad_x))
        .rounded(px(6.))
        .child(button_label(label, size.font_size, weight::SEMIBOLD))
}

/// The footer's Cancel, which closes the modal.
pub(super) fn cancel_button(cx: &mut Context<SettingsView>) -> gpui_kit::Stateful<Div> {
    crate::style::tbtn_label("form-cancel", "Cancel", false, cx)
        .debug_selector(|| "btn:Cancel form".into())
        .on_click(cx.guarded_listener(|this, _, window, cx| this.close_form(window, cx)))
}

/// A form field with its label above.
pub(super) fn labeled(
    label: impl Into<gpui_kit::SharedString>,
    sel: impl Into<String>,
    input: impl IntoElement,
    cx: &App,
) -> Div {
    let sel = sel.into();
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .min_w_0()
        .child(
            text(label.into())
                .size(12.5)
                .leading(1.45)
                .color(tokens(cx).text)
                .nowrap(),
        )
        .child(
            div()
                .flex()
                .debug_selector(move || sel.clone())
                .child(input),
        )
}

impl FormModal {
    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(settings) = self.settings.upgrade() else {
            return div().into_any_element();
        };
        // Focus stays in the modal when what had it is gone, so Escape still closes it.
        if !self.focus.contains_focused(window, cx) {
            let focus = self.focus.clone();
            // Asked again once drawn: a field focused as the form opened is not in the tree yet.
            window.defer(cx, move |window, cx| {
                if !focus.contains_focused(window, cx) {
                    window.focus(&focus, cx);
                }
            });
        }
        let t = tokens(cx);
        let form = self.form;
        let close = {
            let settings = settings.clone();
            move |cx: &mut App, window: &mut Window| {
                settings.update(cx, |s, cx| s.close_form(window, cx));
            }
        };
        let x = {
            let close = close.clone();
            div()
                .id("form-modal-x")
                .debug_selector(|| "form-modal-x".into())
                .ml_auto()
                .flex_none()
                .cursor_pointer()
                .on_hover(cx.guarded_listener(|m, h: &bool, _, cx| {
                    m.hover_x = *h;
                    cx.notify();
                }))
                .on_click(move |_, window, cx| close(cx, window))
                .child(nt_esc_hint(self.hover_x, window, cx))
        };
        let parts = settings.update(cx, |s, cx| s.form_parts(form, window, cx));
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pt(px(12.))
            .px(px(14.))
            .min_h(px(44.))
            .child(
                div().pt(px(2.)).px(px(2.)).min_w_0().child(
                    text(parts.title)
                        .size(14.)
                        .weight(weight::SEMIBOLD)
                        .leading(1.45)
                        .color(t.text),
                ),
            )
            .child(x);
        let viewport = window.viewport_size();
        let panel = modal_panel(cx)
            .w_full()
            .max_h(px(f32::from(viewport.height) * 0.78 - 24.))
            .debug_selector(move || format!("form-modal:{form:?}"))
            .child(head)
            .child(
                div()
                    .id("form-modal-body")
                    .debug_selector(|| "form-modal-body".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(parts.body),
            )
            .children(parts.foot);
        let width = form.width().min(f32::from(viewport.width) - 32.);
        let panel = with_shadow(panel, &MODAL_SHADOW, 16.)
            .id("form-modal")
            .w(px(width))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let (esc, key) = (close.clone(), close.clone());
        modal_scrim_centered(panel)
            .id("v-form-modal")
            .track_focus(&self.focus)
            .occlude()
            // A text field turns Escape into its own action before any key listener hears it.
            .on_action(move |_: &Escape, window, cx| esc(cx, window))
            .on_key_down(move |e: &KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    key(cx, window);
                }
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| close(cx, window))
            .into_any_element()
    }
}

impl Render for FormModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

impl SettingsView {
    /// Shows `form` in the modal, in place of any other; it takes the focus once drawn.
    pub(super) fn open_form(&mut self, form: Form, cx: &mut Context<Self>) {
        if self.form_open() == Some(form) {
            return;
        }
        if let Some(was) = self.form_open() {
            self.forget_form(was, cx);
        }
        let me = cx.entity();
        let modal = cx.new(|cx: &mut Context<FormModal>| {
            cx.guarded_observe(&me, |_, _, cx| cx.notify()).detach();
            FormModal {
                settings: me.downgrade(),
                form,
                focus: cx.focus_handle(),
                hover_x: false,
            }
        });
        cx.set_global(crate::ModalSlot(Some(modal.clone().into())));
        self.form_modal = Some((form, modal));
        cx.notify();
    }

    pub(crate) fn form_open(&self) -> Option<Form> {
        self.form_modal.as_ref().map(|(f, _)| *f)
    }

    /// Closes it as the person does: Escape, its x, a click beside it, or Cancel.
    pub(crate) fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(form) = self.form_open() {
            self.drop_form(form, cx);
            window.focus(&self.focus, cx);
        }
    }

    /// Closes `form` when it is the one open, without a window to focus.
    pub(super) fn drop_form(&mut self, form: Form, cx: &mut Context<Self>) {
        if self.form_open() != Some(form) {
            return;
        }
        self.form_modal = None;
        self.forget_form(form, cx);
        cx.set_global(crate::ModalSlot(None));
        cx.notify();
    }

    /// What a closed form leaves behind. What runs over ssh goes on, and shows in the list.
    fn forget_form(&mut self, form: Form, cx: &mut Context<Self>) {
        match form {
            Form::AddMachine => {
                if !self.flow_running(At::Add) {
                    self.flow_reset(At::Add);
                }
                self.machines.add_error.clear();
            }
            Form::Manager => self.forget_manager_form(),
            Form::Place => self.close_provider(cx),
            Form::Profile => self.close_profile(cx),
            Form::Policy => self.close_policy(cx),
        }
    }

    fn form_parts(&mut self, form: Form, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        match form {
            Form::AddMachine => self.add_machine_parts(window, cx),
            Form::Manager => self.manager_parts(window, cx),
            Form::Place => self.place_parts(window, cx),
            Form::Profile => self.profile_parts(window, cx),
            Form::Policy => self.policy_parts(window, cx),
        }
    }

    /// Opens Add a machine, where it was left.
    pub fn open_add_machine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_form(Form::AddMachine, cx);
        self.focus_add_field(window, cx);
    }

    fn focus_add_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = match self.machines.way {
            AddWay::Link => "machine-link",
            AddWay::Address => "machine-target",
            AddWay::Ssh => "host-ssh",
        };
        let field = self.field(first, FieldOpts::default(), window, cx);
        window.focus(&Focusable::focus_handle(field.read(cx), cx), cx);
    }

    pub fn set_add_way(&mut self, way: AddWay, window: &mut Window, cx: &mut Context<Self>) {
        self.machines.way = way;
        self.machines.add_error.clear();
        self.focus_add_field(window, cx);
        cx.notify();
    }

    /// Its body, and its footer while nothing has started.
    fn add_machine_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        let t = tokens(cx);
        let title = "Add a machine".to_owned();
        let way = self.machines.way;
        // An install under way shows whichever way was last chosen.
        if (way == AddWay::Ssh || self.flow_running(At::Add))
            && let Some(panel) = self.flow_panel(At::Add, cx)
        {
            return Parts {
                title,
                body: body().pb(px(16.)).child(panel),
                foot: None,
            };
        }
        let tab = |id: &'static str, label: &'static str, sel: &'static str, on: bool, cx| {
            let kind = if on { Tbtn::On } else { Tbtn::Default };
            tbtn(id, kind, TbtnSize::BASE, None, cx)
                .debug_selector(move || sel.into())
                .child(button_label(label, 12., weight::MEDIUM))
        };
        let ways = div()
            .flex()
            .gap(px(6.))
            .child(
                tab(
                    "add-way-recur",
                    "It already runs Recur",
                    "btn:It already runs Recur",
                    way != AddWay::Ssh,
                    cx,
                )
                .on_click(cx.guarded_listener(|this, _, window, cx| {
                    this.set_add_way(AddWay::Link, window, cx)
                })),
            )
            .child(
                tab(
                    "add-way-ssh",
                    "Install it over ssh",
                    "btn:Install it over ssh",
                    way == AddWay::Ssh,
                    cx,
                )
                .on_click(cx.guarded_listener(|this, _, window, cx| {
                    this.set_add_way(AddWay::Ssh, window, cx)
                })),
            );
        let help = |s: String| text(s).size(12.).leading(1.45).color(t.muted);
        let manager = {
            let machines = &self.vcx.state.read(cx).machines;
            machines.iter().find(|m| m.manager).map(|m| m.name.clone())
        };
        let mut body = body().child(ways);
        let busy = self.machines.adding;
        let (go_label, go_sel, off): (&str, &str, bool);
        let mut left = None;
        match way {
            AddWay::Link => {
                let field = self.field("machine-link", FieldOpts::default(), window, cx);
                let link = inp(
                    &field,
                    &"https://recur.build/pair/#pair=…".into(),
                    InpStyle::BASE,
                    window,
                    cx,
                );
                body = body
                    .child(labeled(
                        "Paste the pairing link from the other machine",
                        "inp:Pairing link",
                        link,
                        cx,
                    ))
                    .child(help(
                        "Copy it there under Settings > Machines > Pair a desktop, or run recur host pair. It connects through an encrypted relay, so there is nothing to set up on your network.".to_owned(),
                    ));
                let empty = self.field_value("machine-link", cx).trim().is_empty();
                (go_label, go_sel, off) = (
                    if busy { "Adding…" } else { "Add machine" },
                    "btn:Add machine",
                    busy || empty,
                );
                left = Some((
                    "add-by-address",
                    "Connect by address instead",
                    AddWay::Address,
                ));
            }
            AddWay::Address => {
                let target = self.field("machine-target", FieldOpts::default(), window, cx);
                let code = self.field("machine-code", FieldOpts::default(), window, cx);
                let typed = self.field_value("machine-target", cx);
                let link = typed.contains('#');
                let empty = typed.trim().is_empty()
                    || (!link && self.field_value("machine-code", cx).trim().is_empty());
                let addr = inp(
                    &target,
                    &"ssh://user@mini".into(),
                    InpStyle::BASE,
                    window,
                    cx,
                );
                let code = inp(&code, &"ABCD-EFGH".into(), InpStyle::BASE, window, cx);
                body = body
                    .child(
                        div()
                            .flex()
                            .gap(px(10.))
                            .min_w_0()
                            .child(
                                labeled("Address", "inp:Machine address", addr, cx)
                                    .flex_1(),
                            )
                            .child(
                                labeled("Pairing code", "inp:Pairing code", code, cx)
                                    .w(px(140.))
                                    .flex_none(),
                            ),
                    )
                    .child(help(format!(
                        "For Tailscale or ssh: ssh://user@host, or ws:// or wss:// with its tailnet address. Get a code there under Settings > Machines > Pair a desktop.{}",
                        match &manager {
                            Some(m) => format!(" Use the address {m} reaches it by."),
                            None => String::new(),
                        }
                    )));
                (go_label, go_sel, off) = (
                    if busy { "Adding…" } else { "Add machine" },
                    "btn:Add machine",
                    busy || empty,
                );
                left = Some(("add-by-link", "Paste a link instead", AddWay::Link));
            }
            AddWay::Ssh => {
                let field = self.field("host-ssh", FieldOpts::default(), window, cx);
                let host = inp(&field, &"user@mini".into(), InpStyle::BASE, window, cx);
                body = body
                    .child(labeled("SSH host", "inp:SSH host", host, cx))
                    .child(help(match &manager {
                        Some(m) => format!(
                            "{m} installs recur-host there over its own ssh, so use a host {m} can reach. You see every change before anything is installed."
                        ),
                        None => "Recur installs recur-host there with your ssh config, keys and agent. You see every change before anything is installed.".to_owned(),
                    }));
                let empty = self.field_value("host-ssh", cx).trim().is_empty();
                (go_label, go_sel, off) = ("Continue", "btn:Continue", empty);
            }
        }
        if way != AddWay::Ssh && !self.machines.add_error.is_empty() {
            let e = self.machines.add_error.clone();
            let sel = format!("machine-add-error={e}");
            body = body.child(
                field_msg("machine-add-error", &e, Some(false), cx)
                    .debug_selector(move || sel.clone()),
            );
        }
        let body =
            body.capture_key_down(cx.guarded_listener(move |this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "enter" {
                    this.add_machine_go(cx);
                }
            }));
        let go = go_button("add-machine-go", go_label, off, cx)
            .debug_selector(move || go_sel.into())
            .when(!off, |d| {
                d.on_click(cx.guarded_listener(|this, _, _, cx| this.add_machine_go(cx)))
            });
        let left =
            left.map(|(id, label, to)| {
                crate::style::tbtn_label(id, label, false, cx)
                    .debug_selector(move || format!("btn:{label}"))
                    .on_click(cx.guarded_listener(move |this, _, window, cx| {
                        this.set_add_way(to, window, cx)
                    }))
                    .into_any_element()
            });
        Parts {
            title,
            body,
            foot: Some(foot(
                vec![go.into_any_element(), cancel_button(cx).into_any_element()],
                left,
            )),
        }
    }

    fn add_machine_go(&mut self, cx: &mut Context<Self>) {
        match self.machines.way {
            AddWay::Ssh => {
                let id = self.field_value("host-ssh", cx);
                self.look(At::Add, &id, false, cx);
            }
            _ => self.add_machine(cx),
        }
    }
}
