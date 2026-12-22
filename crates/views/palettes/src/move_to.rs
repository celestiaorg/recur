//! "Move to…": which machine a workspace goes to, or where one whose machine is away goes on.

use gpui_kit::base::input::InputState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, Focusable, InteractiveElement, IntoElement,
    KeystrokeEvent, MouseButton, MouseMoveEvent, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use recur_services::api::{NEW_SANDBOX, sandbox_of};
use recur_services::machines::MovePlace;
use recur_ui::fonts::Family;
use recur_ui::guard::Guarded;
use recur_ui::logic::hover_gate::HoverGate;
use recur_ui::set::hsla;
use recur_ui::shadow::with_shadow;
use recur_ui::style::{
    PALETTE_SHADOW, command_palette_panel, footer_key, palette_empty, palette_footer,
    palette_input_row, palette_row, palette_scrim, style_text_input, text_field,
};
use recur_ui::text::{LineHeight, Text, TextStyled, span, text};
use recur_ui::{IconName, Theme, icon};
use recur_view_core::moves::MoveTo;
use recur_view_core::{AppState, ObserveState as _, Topics};

/// What has to be decided once the machine is.
#[derive(Clone, Debug, PartialEq)]
struct Picked {
    place: MovePlace,
    busy: bool,
    children: usize,
    programs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    Place(MovePlace),
    /// A sandbox provider, whose profiles are the next step.
    Provider {
        id: String,
        name: String,
        why_not: String,
    },
    /// Moves once the turn is over.
    Later,
    /// Stops what runs, and moves.
    Now,
    Recover,
    /// A copy goes into the sandbox, and the workspace stays.
    Fork,
    Back,
}

impl Row {
    fn id(&self) -> String {
        match self {
            Row::Place(p) if p.key.is_empty() => "move-here".into(),
            Row::Place(p) => format!("move-{}", p.key),
            Row::Provider { id, .. } => format!("move-{NEW_SANDBOX}{id}"),
            Row::Later => "move-later".into(),
            Row::Now => "move-now".into(),
            Row::Recover => "move-recover".into(),
            Row::Fork => "move-fork".into(),
            Row::Back => "move-back".into(),
        }
    }

    /// Why it cannot be picked; empty when it can.
    fn why_not(&self) -> &str {
        match self {
            Row::Place(p) => &p.why_not,
            Row::Provider { why_not, .. } => why_not,
            _ => "",
        }
    }
}

/// `a`, `a and b`, `a, b and c`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [all @ .., last] => format!("{} and {last}", all.join(", ")),
    }
}

pub struct MovePalette {
    state: Entity<AppState>,
    input: Entity<InputState>,
    sel: usize,
    hover: HoverGate,
    scroll: ScrollHandle,
    was_open: Option<MoveTo>,
    places: Vec<MovePlace>,
    /// The sandbox provider whose profiles are listed.
    provider: Option<String>,
    picked: Option<Picked>,
    _subs: Vec<Subscription>,
}

impl MovePalette {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        let me = cx.entity().downgrade();
        let subs = vec![
            cx.observe_state_in(&state, Topics::ALL, window, |this, _, window, cx| {
                this.sync_open(window, cx)
            }),
            cx.guarded_subscribe(
                &input,
                |this, _, _: &gpui_kit::base::input::InputEvent, cx| {
                    this.sel = this.first(cx);
                    cx.notify();
                },
            ),
            cx.intercept_keystrokes(move |ev, window, cx| {
                let Some(me) = me.upgrade() else { return };
                if me.update(cx, |p, cx| p.on_key(ev, window, cx)) {
                    cx.stop_propagation();
                }
            }),
        ];
        MovePalette {
            state,
            input,
            sel: 0,
            hover: HoverGate::default(),
            scroll: ScrollHandle::new(),
            was_open: None,
            places: Vec::new(),
            provider: None,
            picked: None,
            _subs: subs,
        }
    }

    fn open(&self, cx: &gpui_kit::App) -> Option<MoveTo> {
        self.state.read(cx).overlays.move_to.clone()
    }

    fn close(&self, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| s.close_move(cx));
    }

    fn rows(&self, cx: &gpui_kit::App) -> Vec<Row> {
        let Some(to) = self.open(cx) else {
            return Vec::new();
        };
        match &self.picked {
            Some(_) if to.recover => vec![Row::Recover, Row::Back],
            Some(p) => {
                let mut rows = vec![Row::Later];
                if p.busy {
                    rows.push(Row::Now);
                }
                if p.place.key.starts_with(NEW_SANDBOX) {
                    rows.push(Row::Fork);
                }
                rows.push(Row::Back);
                rows
            }
            None if self.provider.is_some() => {
                let provider = self.provider.as_deref().unwrap_or_default();
                let all = self.profiles(provider).map(|p| Row::Place(p.clone()));
                all.chain([Row::Back]).collect()
            }
            None => {
                let q = self.input.read(cx).value().trim().to_lowercase();
                let has = |name: &str| name.to_lowercase().contains(&q);
                let s = self.state.read(cx);
                let mut rows = Vec::new();
                let mut seen = Vec::new();
                for p in &self.places {
                    let Some((id, _)) = sandbox_of(&p.key) else {
                        if has(&p.name) {
                            rows.push(Row::Place(p.clone()));
                        }
                        continue;
                    };
                    if seen.contains(&id) {
                        continue;
                    }
                    seen.push(id);
                    let name = s.sandbox_choice(&p.key).map(|c| c.provider_name.clone());
                    let name = name.unwrap_or_else(|| id.to_owned());
                    if has(&name) {
                        let mut all = self.profiles(id);
                        let why_not = match all.all(|p| !p.why_not.is_empty()) {
                            true => p.why_not.clone(),
                            false => String::new(),
                        };
                        let id = id.to_owned();
                        rows.push(Row::Provider { id, name, why_not });
                        continue;
                    }
                    let named =
                        |p: &&MovePlace| s.sandbox_choice(&p.key).is_some_and(|c| has(&c.name));
                    rows.extend(
                        self.profiles(id)
                            .filter(named)
                            .map(|p| Row::Place(p.clone())),
                    );
                }
                rows
            }
        }
    }

    /// The places that are new sandboxes of `provider`.
    fn profiles<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = &'a MovePlace> {
        let of = move |p: &&MovePlace| sandbox_of(&p.key).is_some_and(|(id, _)| id == provider);
        self.places.iter().filter(of)
    }

    /// The first row that can be picked.
    fn first(&self, cx: &gpui_kit::App) -> usize {
        let can = |r: &Row| r.why_not().is_empty();
        self.rows(cx).iter().position(can).unwrap_or(0)
    }

    /// Back a step, to the providers or the profiles.
    fn back(&mut self, cx: &mut Context<Self>) {
        match self.picked.is_some() {
            true => self.picked = None,
            false => self.provider = None,
        }
        self.sel = self.first(cx);
        self.scroll.scroll_to_item(self.sel);
        cx.notify();
    }

    fn sync_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.open(cx);
        if open.is_none() && self.was_open.is_none() {
            return;
        }
        if let Some(to) = &open {
            self.places = self.state.read(cx).move_places(to);
            if self.was_open.as_ref() != Some(to) {
                self.picked = None;
                self.provider = None;
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                self.sel = self.first(cx);
                self.hover.reset();
                let id = to.workspace_id.clone();
                self.state.update(cx, |s, cx| s.refresh_save(&id, cx));
                let focus = self.input.focus_handle(cx);
                window.defer(cx, move |window, cx| window.focus(&focus, cx));
            }
        } else if self.input.focus_handle(cx).is_focused(window) {
            window.blur(cx);
        }
        self.was_open = open;
        cx.notify();
    }

    fn pick(&mut self, i: usize, cx: &mut Context<Self>) {
        let (Some(row), Some(to)) = (self.rows(cx).get(i).cloned(), self.open(cx)) else {
            return;
        };
        match row {
            r if !r.why_not().is_empty() => {}
            Row::Place(place) => self.choose(to, place, cx),
            Row::Provider { id, .. } => {
                let all: Vec<MovePlace> = self.profiles(&id).cloned().collect();
                if let [one] = &all[..] {
                    return self.choose(to, one.clone(), cx);
                }
                self.provider = Some(id);
                self.sel = self.first(cx);
                self.scroll.scroll_to_item(self.sel);
                cx.notify();
            }
            Row::Back => self.back(cx),
            Row::Later | Row::Now => self.start(&to, row == Row::Now, cx),
            Row::Fork => {
                let Some(p) = self.picked.take() else { return };
                self.close(cx);
                self.state.update(cx, |s, cx| {
                    s.fork_into_sandbox(&to.workspace_id, &p.place.key, cx)
                });
            }
            Row::Recover => {
                let Some(p) = self.picked.take() else { return };
                self.close(cx);
                self.state.update(cx, |s, cx| {
                    s.recover_workspace(&to.workspace_id, &p.place.key, cx)
                });
            }
        }
    }

    fn start(&mut self, to: &MoveTo, stop: bool, cx: &mut Context<Self>) {
        let Some(p) = self.picked.take() else { return };
        self.close(cx);
        self.state.update(cx, |s, cx| {
            s.start_move(&to.workspace_id, &p.place.key, stop, cx)
        });
    }

    /// Asks what is left to decide: nothing, when nothing runs.
    fn choose(&mut self, to: MoveTo, place: MovePlace, cx: &mut Context<Self>) {
        let s = self.state.read(cx);
        let children = s.workspaces.iter().filter(|w| {
            w.parent_id == to.workspace_id && !w.archived && !w.worktree_path.is_empty()
        });
        let children: Vec<String> = children.map(|w| w.id.clone()).collect();
        let runs = |id: &String| s.workspaces_running.contains(id);
        let busy = runs(&to.workspace_id) || children.iter().any(runs);
        let picked = Picked {
            place,
            busy,
            children: children.len(),
            programs: Vec::new(),
        };
        if to.recover {
            self.picked = Some(picked);
            self.sel = 0;
            return cx.notify();
        }
        let programs = self.state.read(cx).running_programs(&to.workspace_id, cx);
        cx.spawn(async move |this, cx| {
            let programs = programs.await;
            let _ = this.update(cx, |this, cx| {
                if this.open(cx).as_ref() != Some(&to) {
                    return;
                }
                let sandbox = picked.place.key.starts_with(NEW_SANDBOX);
                let ask = busy || picked.children > 0 || !programs.is_empty() || sandbox;
                this.picked = Some(Picked { programs, ..picked });
                this.sel = 0;
                match ask {
                    true => cx.notify(),
                    false => this.start(&to, false, cx),
                }
            });
        })
        .detach();
    }

    fn on_key(&mut self, ev: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.open(cx).is_none() || !self.input.focus_handle(cx).is_focused(window) {
            return false;
        }
        let m = ev.keystroke.modifiers;
        let n = self.rows(cx).len();
        match ev.keystroke.key.as_str() {
            "down" | "up" if !(m.platform || m.control || m.alt) => {
                self.sel = match ev.keystroke.key.as_str() {
                    "down" => (self.sel + 1).min(n.saturating_sub(1)),
                    _ => self.sel.saturating_sub(1),
                };
                self.scroll.scroll_to_item(self.sel);
                cx.notify();
                true
            }
            "enter" => {
                self.pick(self.sel, cx);
                true
            }
            "escape" if self.picked.is_some() || self.provider.is_some() => {
                self.back(cx);
                true
            }
            "escape" => {
                self.close(cx);
                true
            }
            // The question is answered by its rows.
            _ => self.stepped() && !m.platform && !m.control,
        }
    }

    /// Past the first list, where the rows answer and typing does nothing.
    fn stepped(&self) -> bool {
        self.picked.is_some() || self.provider.is_some()
    }

    /// What a person should know before they decide.
    fn notes(&self, to: &MoveTo, cx: &gpui_kit::App) -> Vec<String> {
        let s = self.state.read(cx);
        let Some(p) = &self.picked else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if to.recover {
            let from = s
                .machine_name(&to.workspace_id)
                .unwrap_or("its machine")
                .to_owned();
            let saved = s.saved_line(&to.workspace_id).unwrap_or_default();
            out.push(
                format!("It goes on from its last backup. {saved}")
                    .trim()
                    .to_owned(),
            );
            out.push(format!(
                "What was done on {from} since then is only there. When {from} is back its copy is read-only, and you keep or discard it."
            ));
            let left = s.save_left(&to.workspace_id);
            if !left.is_empty() {
                out.push(format!("Not in the backup: {}.", left.join(", ")));
            }
            return out;
        }
        if p.busy {
            out.push("An agent is at work.".into());
        }
        match p.children {
            0 => {}
            1 => out.push("Its subagent's workspace goes along.".into()),
            n => out.push(format!("Its {n} subagents' workspaces go along.")),
        }
        if !p.programs.is_empty() {
            let ends = match p.programs.len() {
                1 => "ends",
                _ => "end",
            };
            out.push(format!("{} {ends} with the move.", listed(&p.programs)));
        }
        out
    }
}

impl MovePalette {
    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(to) = self.open(cx) else {
            return div().into_any_element();
        };
        style_text_input(&self.input, cx);
        let t = Theme::of(cx).tokens;
        let rows = self.rows(cx);
        let project = {
            let s = self.state.read(cx);
            let w = s.workspace(&to.workspace_id);
            let p = w.and_then(|w| s.project(&w.project_id));
            p.map(|p| p.name.clone()).unwrap_or_default()
        };
        let placeholder: SharedString = match to.recover {
            true => "Continue on…".into(),
            false => "Move to…".into(),
        };
        let asked = self.picked.as_ref().map(|p| match p.place.key.is_empty() {
            true => "this machine".to_owned(),
            false => p.place.name.clone(),
        });
        let title = asked.map(|name| match to.recover {
            true => format!("Continue on {name}"),
            false => format!("Move to {name}"),
        });
        let s = self.state.read(cx);
        let choice = |key: &str| s.sandbox_choice(key).cloned();
        let title = title.or_else(|| {
            let id = self.provider.as_deref()?;
            let c = self.profiles(id).find_map(|p| choice(&p.key));
            let name = c.map_or(id.to_owned(), |c| c.provider_name);
            Some(format!("New sandbox on {name}"))
        });
        let profiles = self.provider.is_some();
        let head = palette_input_row(true, cx)
            .child(
                icon(IconName::ArrowRightLeft)
                    .size(px(14.))
                    .color(hsla(t.faint)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .p(px(1.))
                    .relative()
                    .child(
                        div()
                            .w_full()
                            .when(title.is_some(), |d| d.opacity(0.))
                            .child(text_field(
                                &self.input,
                                &placeholder,
                                t.faint,
                                Family::Ui,
                                13.,
                                window,
                                cx,
                            )),
                    )
                    .children(title.map(|title| {
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .child(text(title).size(13.).color(t.text).nowrap())
                    })),
            );
        let notes = self.notes(&to, cx);
        let notes = (!notes.is_empty()).then(|| {
            div()
                .debug_selector(|| "move-notes".into())
                .flex()
                .flex_col()
                .gap(px(6.))
                .px(px(14.))
                .pt(px(10.))
                .pb(px(6.))
                .children(
                    notes
                        .into_iter()
                        .map(|n| text(n).size(12.).leading(1.45).color(t.muted)),
                )
        });
        let list: AnyElement = if rows.is_empty() {
            palette_empty("No such machine", true, cx).into_any_element()
        } else {
            let items = rows.iter().enumerate().map(|(i, r)| {
                let on = i == self.sel;
                let off = !r.why_not().is_empty();
                let (lead, label, sub) = match r {
                    Row::Place(p) if p.key.starts_with(NEW_SANDBOX) => {
                        let c = choice(&p.key);
                        let label = match &c {
                            Some(c) if profiles => c.name.clone(),
                            Some(c) => c.label(),
                            None => p.name.clone(),
                        };
                        let sub = match c {
                            _ if off => p.why_not.clone(),
                            Some(c) if profiles => {
                                format!("{} CPU, {} GB", c.cpus, c.memory_mb / 1024)
                            }
                            _ => "New sandbox".into(),
                        };
                        (Some(IconName::Box), label, sub)
                    }
                    Row::Provider { name, why_not, .. } => {
                        let sub = match off {
                            true => why_not.clone(),
                            false => "New sandbox".into(),
                        };
                        (Some(IconName::Box), name.clone(), sub)
                    }
                    Row::Place(p) => (
                        Some(match (p.key.as_str(), off) {
                            ("", _) => IconName::Monitor,
                            (_, true) => IconName::ServerOff,
                            _ => IconName::Server,
                        }),
                        p.name.clone(),
                        match (off, p.there) {
                            (true, _) => p.why_not.clone(),
                            (_, true) => String::new(),
                            _ => format!("Sets {project} up there first"),
                        },
                    ),
                    Row::Later if self.picked.as_ref().is_some_and(|p| p.busy) => {
                        (None, "Move when this turn ends".into(), String::new())
                    }
                    Row::Later => (None, "Move".into(), String::new()),
                    Row::Fork => (
                        None,
                        "Send a copy and keep this one here".into(),
                        String::new(),
                    ),
                    Row::Now => (None, "Stop and move now".into(), String::new()),
                    Row::Recover => {
                        let here = self.picked.as_ref().is_some_and(|p| p.place.key.is_empty());
                        let label = if here {
                            "Continue here"
                        } else {
                            "Continue there"
                        };
                        (None, label.into(), String::new())
                    }
                    Row::Back if self.picked.is_none() => (None, "Back".into(), String::new()),
                    Row::Back => (None, "Choose another machine".into(), String::new()),
                };
                let sel = r.id();
                let color = match (off, r) {
                    (true, _) => t.faint,
                    (_, Row::Back) => t.muted,
                    _ => t.text,
                };
                palette_row(SharedString::from(sel.clone()), on && !off, true, cx)
                    .debug_selector(|| sel)
                    .aria_label(format!("{label} {sub}"))
                    .gap(px(10.))
                    .when(off, |d| d.cursor_default())
                    .children(lead.map(|n| icon(n).size(px(13.)).color(hsla(t.faint))))
                    .child(
                        text(label)
                            .size(12.5)
                            .line_height(LineHeight::Scale(1.3))
                            .color(color)
                            .nowrap(),
                    )
                    .when(!sub.is_empty(), |d| {
                        d.child(
                            div()
                                .ml_auto()
                                .min_w_0()
                                .child(text(sub).size(11.).color(t.faint).truncate()),
                        )
                    })
                    .on_mouse_move(cx.guarded_listener(move |p, ev: &MouseMoveEvent, _, cx| {
                        if p.hover
                            .allows(f32::from(ev.position.x), f32::from(ev.position.y))
                            && p.sel != i
                        {
                            p.sel = i;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.guarded_listener(move |p, _, _, cx| p.pick(i, cx)))
                    .into_any_element()
            });
            div()
                .id("move-list")
                .track_scroll(&self.scroll)
                .overflow_y_scroll()
                .min_h_0()
                .p(px(4.))
                .flex()
                .flex_col()
                .children(items)
                .into_any_element()
        };
        let foot = palette_footer(true, cx)
            .rounded_b(px(9.))
            .flex_wrap()
            .gap_x(px(14.))
            .gap_y(px(8.))
            .child(Text::from_spans(vec![
                footer_key("↑↓", cx),
                span("navigate"),
            ]))
            .child(Text::from_spans(vec![footer_key("↵", cx), span("choose")]))
            .child(Text::from_spans(vec![
                footer_key("esc", cx),
                span(match self.stepped() {
                    true => "back",
                    false => "close",
                }),
            ]));
        let vh = f32::from(window.viewport_size().height);
        let panel = command_palette_panel(cx)
            .w_full()
            .max_h(px(vh * 0.56))
            .child(head)
            .children(notes)
            .child(list)
            .child(foot);
        let width = 460f32.min(f32::from(window.viewport_size().width) * 0.92);
        let panel = with_shadow(panel, &PALETTE_SHADOW, 10.)
            .id("move-palette")
            .debug_selector(|| "move-palette".into())
            .w(px(width))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        palette_scrim(window, panel)
            .id("move-palette-bg")
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.guarded_listener(|p, _, _, cx| p.close(cx)),
            )
            .into_any_element()
    }
}

impl Render for MovePalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_listed() {
        let l = |n: &[&str]| listed(&n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(l(&["a"]), "a");
        assert_eq!(l(&["a", "b"]), "a and b");
        assert_eq!(l(&["a", "b", "c"]), "a, b and c");
    }
}
