//! What a view says over something that is on an unreachable machine, on its way to another, or
//! has a copy left somewhere: quiet strips, each with what can be done.

use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use recur_services::api::{MoveStep, SandboxAction, SandboxState};
use recur_services::machines::MachineState;
use recur_ui::set::hsla;
use recur_ui::text::{TextStyled, text};
use recur_ui::{IconName, Theme, icon};
use recur_view_core::AppState;
use recur_view_core::moves::capital;

type Act = Box<dyn Fn(&mut App)>;

fn action(id: &'static str, label: &str, aria: String, act: Act, cx: &App) -> AnyElement {
    let t = Theme::of(cx).tokens;
    let ring = t.amber.fade(0.7);
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(4.))
        .border_1()
        .border_color(hsla(recur_ui::color::TRANSPARENT))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |d| d.border_color(hsla(ring)))
        .aria_label(aria)
        .on_click(move |_, _, cx| act(cx))
        .child(text(label.to_owned()).size(12.).color(t.amber).nowrap())
        .into_any_element()
}

fn strip(sel: String, mark: IconName, said: String, acts: Vec<AnyElement>, cx: &App) -> AnyElement {
    let t = Theme::of(cx).tokens;
    div()
        .debug_selector(move || sel.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(14.))
        .py(px(6.))
        // As high as one with actions.
        .min_h(px(35.))
        .bg(hsla(t.pane_2))
        .border_b_1()
        .border_color(hsla(t.line))
        .child(icon(mark).size(px(13.)).color(t.muted))
        .child(
            div()
                .min_w_0()
                .child(text(said).size(12.).leading(1.4).color(t.muted)),
        )
        .children(acts)
        .into_any_element()
}

/// Every strip over the workspace `id`.
pub fn workspace_strips(state: &Entity<AppState>, id: &str, cx: &App) -> Vec<AnyElement> {
    let mut out: Vec<AnyElement> = move_strip(state, id, cx).into_iter().collect();
    out.extend(sandbox_strip(state, id, cx));
    let s = state.read(cx);
    if s.moving(id).is_none() && s.sandbox(id).is_none() {
        out.extend(offline_strip(state, id, cx));
    }
    out.extend(copy_strips(state, id, cx));
    out
}

/// On the state, about a workspace.
fn on(
    state: &Entity<AppState>,
    id: &str,
    f: impl Fn(&mut AppState, &str, &mut gpui_kit::Context<AppState>) + 'static,
) -> Act {
    let (state, id) = (state.clone(), id.to_owned());
    Box::new(move |cx| state.update(cx, |s, cx| f(s, &id, cx)))
}

fn continue_elsewhere(state: &Entity<AppState>, id: &str, cx: &App) -> AnyElement {
    action(
        "recover-open",
        "Continue elsewhere…",
        "Continue on another machine".into(),
        on(state, id, |s, id, cx| s.open_move(id, cx)),
        cx,
    )
}

fn move_strip(state: &Entity<AppState>, id: &str, cx: &App) -> Option<AnyElement> {
    let s = state.read(cx);
    // One under way is the workspace's overlay.
    let m = s.move_of(id).filter(|m| m.over())?;
    let line = s.move_line(m);
    let mut acts = Vec::new();
    if m.step == MoveStep::Arrived {
        let from = s.move_place(&m.from, &m.from_name);
        let copy = on(state, id, |s, id, cx| s.copy_missing(id, cx));
        let label = format!("Copy from {from}");
        acts.push(action("move-copy", &label, label.clone(), copy, cx));
        let away = on(state, id, |s, id, cx| s.cancel_move(id, cx));
        acts.push(action(
            "move-dismiss",
            "Not now",
            "Do not copy them".into(),
            away,
            cx,
        ));
        return Some(strip("move-arrived".into(), IconName::File, line, acts, cx));
    }
    let again = on(state, id, |s, id, cx| s.retry_move(id, cx));
    acts.push(action(
        "move-retry",
        "Try again",
        "Try the move again".into(),
        again,
        cx,
    ));
    let away = on(state, id, |s, id, cx| s.cancel_move(id, cx));
    acts.push(action(
        "move-dismiss",
        "Dismiss",
        "Dismiss".into(),
        away,
        cx,
    ));
    Some(strip(
        "move-failed".into(),
        IconName::TriangleAlert,
        line,
        acts,
        cx,
    ))
}

fn copy_strips(state: &Entity<AppState>, id: &str, cx: &App) -> Vec<AnyElement> {
    let s = state.read(cx);
    let mut out = Vec::new();
    for c in s.copies(id) {
        let name = s.move_place(&c.machine, "");
        let said = match c.lost {
            true => format!(
                "{} still has the copy from before this workspace went on from its backup. What was done there after that is only in it.",
                capital(&name)
            ),
            false => format!(
                "{} still has a copy that changed after this workspace was moved.",
                capital(&name)
            ),
        };
        let machine = c.machine.clone();
        let keep = on(state, id, move |s, id, cx| {
            s.end_copy(id, &machine, true, cx)
        });
        let armed = s.copy_armed(id, &c.machine);
        let machine = c.machine.clone();
        let discard = on(state, id, move |s, id, cx| s.discard_copy(id, &machine, cx));
        let label = match armed {
            true => "Discard it for good",
            false => "Discard",
        };
        out.push(strip(
            format!("copy:{}", c.machine),
            IconName::Copy,
            said,
            vec![
                action(
                    "copy-keep",
                    "Keep as a workspace",
                    format!("Keep the copy on {name} as a workspace of its own"),
                    keep,
                    cx,
                ),
                action(
                    "copy-discard",
                    label,
                    format!("Discard the copy on {name}"),
                    discard,
                    cx,
                ),
            ],
            cx,
        ));
    }
    out
}

/// A workspace on its way into a sandbox, which has no card of its own yet.
fn sandbox_strip(state: &Entity<AppState>, id: &str, cx: &App) -> Option<AnyElement> {
    use SandboxAction as A;
    let s = state.read(cx);
    if s.moving(id).is_some() {
        return None;
    }
    let act = |sel: &'static str, label: &str, a: A| {
        let does = on(state, id, move |s, id, cx| s.act_on_sandbox(id, a, cx));
        action(sel, label, label.to_owned(), does, cx)
    };
    if let Some(b) = s.sandbox_to_be(id) {
        let (said, acts) = match b.state {
            SandboxState::Failed => (
                format!("Not moved into a sandbox. {}", b.why),
                vec![
                    act("sandbox-retry", "Try again", A::Retry),
                    act("sandbox-cancel", "Dismiss", A::Cancel),
                ],
            ),
            _ => (
                format!("{} The workspace works here until then.", s.sandbox_line(b)),
                vec![act("sandbox-cancel", "Cancel", A::Cancel)],
            ),
        };
        return Some(strip("sandbox-in".into(), IconName::Box, said, acts, cx));
    }
    // The sandbox's own state and actions are in its card under the title bar.
    None
}

/// A strip over the view of `id`, while its machine is out of reach.
pub fn offline_strip(state: &Entity<AppState>, id: &str, cx: &App) -> Option<AnyElement> {
    let s = state.read(cx);
    let why = s.offline_reason(id)?;
    let said = match s.released(id) {
        Some(_) => why.clone(),
        None => {
            let shown = match s.saved_line(id).filter(|l| l.starts_with("Backed up")) {
                Some(saved) => format!("This is its last backup. {saved}"),
                None => "This is what it last sent.".to_owned(),
            };
            format!("{why} {shown} Drafts are kept, and changes work again when it is back.")
        }
    };
    let retry = s
        .machine(id)
        .filter(|m| matches!(m.state, MachineState::Offline(_)));
    let mut acts = Vec::new();
    if let Some(m) = retry {
        let (key, machines) = (m.key.clone(), s.services().machines.clone());
        let act: Act = Box::new(move |_| machines.retry(&key));
        acts.push(action(
            "offline-retry",
            "Retry",
            format!("Retry {}", m.name),
            act,
            cx,
        ));
    }
    if s.can_recover(id) {
        acts.push(continue_elsewhere(state, id, cx));
    }
    Some(strip(
        format!("offline={why}"),
        IconName::TriangleAlert,
        said,
        acts,
        cx,
    ))
}
