//! The panel of a workspace's sandbox, below its mark in the title bar.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, px,
};
use recur_services::api::{Sandbox, SandboxAction, SandboxState};
use recur_ui::fonts::weight;
use recur_ui::logic::menu_space::MENU_GAP_PX;
use recur_ui::shadow::{css_box_shadow, with_shadow};
use recur_ui::style::{self, Tbtn, TbtnSize, button_label, tbtn};
use recur_ui::text::{TextStyled, text};
use recur_ui::{IconName, Theme, icon, rgba};
use recur_view_core::AppState;
use recur_view_core::sandboxes::{
    kind_name, now_ms, sandbox_icon, sandbox_schedule, sandbox_status, state_word,
};

/// What its state is for: the buttons of the card.
fn actions(b: &Sandbox) -> Vec<(SandboxAction, &'static str)> {
    use SandboxAction as A;
    match b.state {
        SandboxState::Starting => vec![(A::Cancel, "Cancel")],
        SandboxState::Failed => vec![(A::Retry, "Try again")],
        SandboxState::Lost => vec![(A::Retry, "Continue in a new sandbox")],
        _ if b.deleted => vec![(A::Wake, "Start again")],
        _ if b.since == 0 => vec![(A::Wake, "Wake")],
        _ => vec![(A::Sleep, "Sleep"), (A::Keep, "Keep awake 1h")],
    }
}

pub(crate) fn panel(state: &Entity<AppState>, id: &str, cx: &mut App) -> Option<AnyElement> {
    let b = state.read(cx).sandbox(id)?.clone();
    let t = Theme::of(cx).tokens;
    let mark = match sandbox_icon(b.state, b.since != 0) {
        IconName::Loader => recur_ui::isolated::spinner(14., t.muted, cx),
        name => icon(name).size(px(14.)).color(t.muted).into_any_element(),
    };
    let cx: &App = cx;
    let s = state.read(cx);
    let now = now_ms();
    let update = |f: fn(&mut AppState, &str, &mut gpui_kit::Context<AppState>)| {
        let (state, id) = (state.clone(), id.to_owned());
        move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut App| {
            state.update(cx, |s, cx| f(s, &id, cx))
        }
    };
    let delete = |a: SandboxAction| {
        let (state, id) = (state.clone(), b.workspace_id.clone());
        move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut App| {
            state.update(cx, |s, cx| s.delete_sandbox(&id, a, cx))
        }
    };
    let button = |sel: &'static str, kind: Tbtn, label: &'static str| {
        tbtn(sel, kind, TbtnSize::BASE, None, cx)
            .debug_selector(move || sel.into())
            .child(button_label(label, 12., weight::MEDIUM))
    };

    let can_move = s.can_move(id) || s.can_recover(id);
    let can_delete = !b.deleted
        && !matches!(
            b.state,
            SandboxState::Lost | SandboxState::Starting | SandboxState::Failed
        );
    let bottom = if s.sandbox_armed() {
        let said = match b.unsaved {
            true => {
                "The workspace is kept. Continuing it starts a new sandbox from the backup. Some work on the disk isn't backed up yet."
            }
            false => "The workspace is kept. Continuing it starts a new sandbox from the backup.",
        };
        let mut buttons = div().flex().flex_wrap().gap(px(6.));
        buttons = match b.unsaved {
            true => buttons
                .child(
                    button("sandbox-delete-save", Tbtn::Danger, "Back up and delete")
                        .on_click(delete(SandboxAction::Delete)),
                )
                .child(
                    button(
                        "sandbox-delete-discard",
                        Tbtn::Danger,
                        "Delete without backup",
                    )
                    .on_click(delete(SandboxAction::Discard)),
                ),
            false => buttons.child(
                button("sandbox-delete-save", Tbtn::Danger, "Delete sandbox")
                    .on_click(delete(SandboxAction::Delete)),
            ),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .pt(px(10.))
            .border_t_1()
            .border_color(t.line)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        text("Delete this sandbox?")
                            .size(12.5)
                            .weight(weight::SEMIBOLD)
                            .color(t.text),
                    )
                    .child(
                        div()
                            .id("sandbox-delete-cancel")
                            .debug_selector(|| "sandbox-delete-cancel".into())
                            .cursor_pointer()
                            .text_color(t.muted)
                            .hover(|d| d.text_color(t.text))
                            .child(text("Cancel").size(12.))
                            .on_click(update(|s, _, cx| s.disarm_sandbox(cx))),
                    ),
            )
            .child(text(said).size(12.).color(t.muted).leading(1.4))
            .child(buttons)
    } else {
        let mut row = div().flex().items_center().gap(px(6.));
        for (a, label) in actions(&b) {
            let sel = match a {
                SandboxAction::Keep => "sandbox-keep",
                SandboxAction::Sleep => "sandbox-sleep",
                _ => "sandbox-act",
            };
            let (state, id) = (state.clone(), b.workspace_id.clone());
            row =
                row.child(button(sel, Tbtn::Default, label).on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.act_on_sandbox(&id, a, cx))
                }));
        }
        if can_move || can_delete {
            row = row
                .child(div().flex_1())
                .child(more(state, id, &b, can_move, can_delete, cx));
        }
        row
    };

    let provider = match b.provider_name == kind_name(b.kind) {
        true => b.provider_name.clone(),
        false => format!("{} · {}", b.provider_name, kind_name(b.kind)),
    };
    let line = |said: String| text(said).size(12.).color(t.muted).leading(1.4);
    let sel = format!("sandbox-panel:{}", state_word(b.state));
    let close = state.clone();
    let card = style::card(t.rail, t.line, 10.)
        .id("sandbox-panel")
        .debug_selector(move || sel.clone())
        .w(px(320.))
        .p(px(14.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .occlude()
        // The menu hangs below the card: a press there closes the menu, not the card.
        .on_mouse_down_out(move |_, _, cx| {
            close.update(cx, |s, cx| match s.sandbox_menu() {
                true => s.set_sandbox_menu(false, cx),
                false => s.close_sandbox_panel(cx),
            })
        })
        .on_click({
            let state = state.clone();
            move |_, _, cx| {
                cx.stop_propagation();
                state.update(cx, |s, cx| s.set_sandbox_menu(false, cx));
            }
        })
        .child(
            div().flex().items_center().gap(px(8.)).child(mark).child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .gap(px(5.))
                    .child(
                        text(b.profile_name.clone())
                            .size(13.)
                            .weight(weight::SEMIBOLD)
                            .color(t.text)
                            .nowrap(),
                    )
                    .child(
                        text(format!("· {provider}"))
                            .size(13.)
                            .color(t.faint)
                            .nowrap()
                            .truncate(),
                    ),
            ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    text(sandbox_status(&b, now))
                        .size(12.5)
                        .color(t.text)
                        .leading(1.4),
                )
                .children(sandbox_schedule(&b, now).map(line))
                .when(!b.why.is_empty(), |d| d.child(line(b.why.clone())))
                .children(s.sandbox_note(&b).map(|n| line(n.into())))
                .children(
                    s.sandbox_saved(&b)
                        .map(|saved| div().pt(px(3.)).child(text(saved).size(11.).color(t.faint))),
                ),
        )
        .child(bottom);
    Some(
        deferred(
            div()
                .absolute()
                .top(gpui_kit::relative(1.))
                .mt(px(MENU_GAP_PX))
                .left_0()
                .child(with_shadow(
                    card,
                    &[css_box_shadow(0., 8., 24., 0., rgba(0, 0, 0, 0.35))],
                    10.,
                )),
        )
        .with_priority(90)
        .into_any_element(),
    )
}

/// `⋯` and its menu: what is done rarely.
fn more(
    state: &Entity<AppState>,
    id: &str,
    b: &Sandbox,
    can_move: bool,
    can_delete: bool,
    cx: &App,
) -> AnyElement {
    let t = Theme::of(cx).tokens;
    let open = state.read(cx).sandbox_menu();
    let toggle = {
        let state = state.clone();
        move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut App| {
            cx.stop_propagation();
            state.update(cx, |s, cx| s.set_sandbox_menu(!open, cx));
        }
    };
    let button = tbtn(
        "sandbox-more",
        if open { Tbtn::On } else { Tbtn::Default },
        TbtnSize::BASE,
        None,
        cx,
    )
    .debug_selector(|| "sandbox-more".into())
    .child(icon(IconName::Ellipsis).size(px(14.)).color(t.muted))
    .on_click(toggle);
    let mut root = div().relative().child(button);
    if !open {
        return root.into_any_element();
    }
    // Items act on the press: the card's press-outside closes the menu before a click lands.
    let item = |sel: &'static str, label: &'static str, color, f: Box<dyn Fn(&mut App)>| {
        div()
            .id(sel)
            .debug_selector(move || sel.into())
            .py(px(6.))
            .px(px(10.))
            .rounded(px(5.))
            .cursor_pointer()
            .hover(|d| d.bg(t.pane))
            .child(text(label).size(12.5).color(color).nowrap())
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.stop_propagation();
                f(cx)
            })
    };
    let mut menu = style::menu_panel(cx)
        .id("sandbox-menu")
        .debug_selector(|| "sandbox-menu".into())
        .min_w(px(170.))
        .occlude();
    if can_move {
        let (state, id) = (state.clone(), id.to_owned());
        menu = menu.child(item(
            "sandbox-move",
            "Move to…",
            t.text,
            Box::new(move |cx| {
                state.update(cx, |s, cx| {
                    s.close_sandbox_panel(cx);
                    s.open_move(&id, cx);
                })
            }),
        ));
    }
    if can_delete {
        let (state, id) = (state.clone(), b.workspace_id.clone());
        menu = menu.child(item(
            "sandbox-delete",
            "Delete sandbox…",
            t.coral,
            Box::new(move |cx| {
                state.update(cx, |s, cx| s.delete_sandbox(&id, SandboxAction::Delete, cx))
            }),
        ));
    }
    // Painted after the card, whose edge it hangs over.
    root = root.child(
        deferred(div().absolute().top(px(30.)).right_0().child(with_shadow(
            menu,
            &style::MENU_SHADOW,
            8.,
        )))
        .with_priority(91),
    );
    root.into_any_element()
}
