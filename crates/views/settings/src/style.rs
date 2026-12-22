//! The page styles live in `recur_ui::set` (project settings share them). Here every control is
//! a tab stop with the focus ring.

use gpui_kit::{App, Div, ElementId, InteractiveElement, SharedString, Stateful, Styled, px};
pub use recur_ui::set::*;

/// Makes `el` a tab stop with the focus ring.
pub(crate) fn stop(el: Stateful<Div>, disabled: bool, cx: &App) -> Stateful<Div> {
    if disabled {
        return el;
    }
    let ring = tokens(cx).amber.fade(0.7);
    el.tab_index(0)
        .focus_visible(move |s| s.border(px(2.)).border_color(hsla(ring)))
}

pub fn tbtn(id: impl Into<ElementId>, disabled: bool, cx: &App) -> Stateful<Div> {
    stop(recur_ui::set::tbtn(id, disabled, cx), disabled, cx)
}

pub fn tbtn_label(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let label = label.into();
    let b = recur_ui::set::tbtn_label(id, label, disabled, cx);
    stop(b, disabled, cx)
}

pub fn danger_btn(
    id: impl Into<ElementId>,
    solid: bool,
    disabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let b = recur_ui::set::danger_btn(id, solid, disabled, cx);
    stop(b, disabled, cx)
}

pub fn tog(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    disabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let t = recur_ui::set::tog(id, label, on, disabled, cx);
    stop(t, disabled, cx)
}
