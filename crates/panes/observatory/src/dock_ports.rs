//! The ports of a workspace on another machine, in its terminals' strip: what listens there, what
//! of it is at `localhost` here, and a way to end that. A local workspace has none of this.

use std::time::Duration;

use gpui_kit::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use recur_services::api::WorkspacePort;
use recur_services::machines::Forward;
use recur_ui::IconName;
use recur_ui::guard::Guarded;
use recur_ui::style::toggle;
use recur_ui::text::{TextStyled, text};
use recur_ui::tooltip::titled;
use recur_ui::widgets::tab_strip_action;
use recur_ui::{Theme, icon};
use recur_view_core::ports::{forward_key, local_url};
use recur_view_review::style::hsla;

use crate::dock::TerminalDock;

const WATCH: Duration = Duration::from_millis(2500);

#[derive(Default)]
pub(crate) struct Ports {
    list: Vec<WorkspacePort>,
    error: String,
    menu: bool,
    hover: bool,
    /// Ended by the person, so not forwarded by itself again while something listens.
    ended: std::collections::HashSet<u16>,
    watching: bool,
}

impl TerminalDock {
    /// Another machine has the workspace.
    fn elsewhere(&self, cx: &App) -> bool {
        self.state.read(cx).place(self.workspace_id()).is_some()
    }

    fn project(&self, cx: &App) -> String {
        let s = self.state.read(cx);
        let ws = s.workspace(self.workspace_id());
        ws.map(|w| w.project_id.clone()).unwrap_or_default()
    }

    fn follows_ports(&self, cx: &App) -> bool {
        let auto = || self.state.read(cx).forwards_project(&self.project(cx));
        self.elsewhere(cx) && (self.ports.menu || auto())
    }

    /// Looks at the ports there while the list shows or they are forwarded by themselves.
    pub(crate) fn watch_ports(&mut self, cx: &mut Context<Self>) {
        if self.ports.watching || !self.follows_ports(cx) {
            return;
        }
        self.ports.watching = true;
        let (services, ws) = (self.services.clone(), self.workspace_id().to_owned());
        cx.spawn(async move |this, cx| {
            loop {
                let listed = services.terminal.list_ports(&ws).await;
                let go_on = this.update(cx, |d, cx| {
                    match listed {
                        Ok(list) => d.saw_ports(list, cx),
                        Err(e) => {
                            if d.ports.error != e.message {
                                d.ports.error = e.message;
                                cx.notify();
                            }
                        }
                    }
                    d.ports.watching = d.follows_ports(cx);
                    d.ports.watching
                });
                if !go_on.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(WATCH).await;
            }
        })
        .detach();
    }

    fn saw_ports(&mut self, list: Vec<WorkspacePort>, cx: &mut Context<Self>) {
        let live = |port: u16| {
            let mut all = list.iter();
            all.any(|p| forward_key(p) == port && p.listening)
        };
        self.ports.ended.retain(|p| live(*p));
        let ws = self.workspace_id().to_owned();
        let state = self.state.clone();
        if state.read(cx).forwards_project(&self.project(cx)) {
            let new: Vec<u16> = list
                .iter()
                .filter(|p| p.listening)
                .map(forward_key)
                .filter(|p| !self.ports.ended.contains(p))
                .filter(|p| state.read(cx).forward_of(&ws, *p).is_none())
                .collect();
            for port in new {
                state.update(cx, |s, cx| s.forward(&ws, port, true, cx).detach());
            }
        }
        if self.ports.list != list || !self.ports.error.is_empty() {
            self.ports.error.clear();
            self.ports.list = list;
            cx.notify();
        }
    }

    /// The button of a workspace on another machine, and the list it opens.
    pub(crate) fn render_ports(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.elsewhere(cx) {
            return None;
        }
        let t = Theme::of(cx).tokens;
        let ws = self.workspace_id().to_owned();
        let s = self.state.read(cx);
        let name = s.machine_name(&ws).unwrap_or_default().to_owned();
        let here: Vec<Forward> = s
            .services()
            .machines
            .forwards()
            .into_iter()
            .filter(|f| f.workspace_id == ws)
            .collect();
        let mut trigger = tab_strip_action("term-ports", self.ports.menu, false, cx)
            .debug_selector(|| "term-act:ports".into())
            .gap(px(3.))
            .child(icon(IconName::Globe).size(px(15.)))
            .on_hover(cx.guarded_listener(|d, on: &bool, _, _| d.ports.hover = *on))
            .on_click(cx.guarded_listener(|d, _, _, cx| {
                d.ports.menu = !d.ports.menu;
                d.watch_ports(cx);
                cx.notify();
            }));
        if !here.is_empty() {
            trigger = trigger.child(text(here.len().to_string()).size(11.).tabular());
        }
        let mut root =
            div()
                .relative()
                .child(titled("term-ports-t", format!("Ports on {name}"), trigger));
        if !self.ports.menu {
            return Some(root.into_any_element());
        }
        let mut menu = recur_ui::style::menu_panel(cx)
            .id("term-ports-menu")
            .debug_selector(|| "term-ports-menu".into())
            .w(px(340.))
            .occlude()
            .on_mouse_down_out(cx.guarded_listener(|d, _, _, cx| {
                if !d.ports.hover {
                    d.ports.menu = false;
                    cx.notify();
                }
            }));
        menu = menu.child(
            div().px(px(8.)).pt(px(5.)).pb(px(3.)).child(
                text(format!("Ports on {name}"))
                    .size(11.)
                    .color(t.faint)
                    .truncate(),
            ),
        );
        // One that is forwarded stays in the list while nothing listens there.
        let mut rows: Vec<WorkspacePort> = self.ports.list.clone();
        for f in &here {
            if !rows.iter().any(|p| forward_key(p) == f.port) {
                rows.push(WorkspacePort {
                    port: f.port,
                    own: f.port == 0,
                    ..WorkspacePort::default()
                });
            }
        }
        if rows.is_empty() {
            let said = match self.ports.error.as_str() {
                "" => format!("Nothing of this workspace listens on {name}."),
                e => e.to_owned(),
            };
            menu = menu.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .child(text(said).size(12.).leading(1.4).color(t.muted)),
            );
        }
        for p in rows {
            let f = here.iter().find(|f| f.port == forward_key(&p)).cloned();
            menu = menu.child(self.port_row(&p, f, cx));
        }
        let project = self.project(cx);
        let auto = self.state.read(cx).forwards_project(&project);
        menu = menu.child(
            div()
                .mt(px(4.))
                .pt(px(8.))
                .pb(px(5.))
                .px(px(8.))
                .border_t_1()
                .border_color(hsla(t.line_soft))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div().flex_1().min_w_0().child(
                        text("Forward this project's ports automatically")
                            .size(12.)
                            .color(t.muted),
                    ),
                )
                .child(
                    toggle("term-ports-auto", auto, false, cx)
                        .debug_selector(move || format!("term-ports-auto:{auto}"))
                        .on_click(cx.guarded_listener(move |d, _, _, cx| {
                            let project = project.clone();
                            d.ports.ended.clear();
                            d.state
                                .update(cx, |s, cx| s.set_forwards_project(&project, !auto, cx));
                            d.watch_ports(cx);
                        })),
                ),
        );
        root = root.child(
            gpui_kit::deferred(
                div()
                    .absolute()
                    .top(gpui_kit::relative(1.))
                    .right_0()
                    .mt(px(4.))
                    .child(recur_ui::shadow::with_shadow(
                        menu,
                        &recur_ui::style::MENU_SHADOW,
                        8.,
                    )),
            )
            .with_priority(210),
        );
        Some(root.into_any_element())
    }

    fn port_row(
        &self,
        p: &WorkspacePort,
        f: Option<Forward>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = Theme::of(cx).tokens;
        let key = forward_key(p);
        let ws = self.workspace_id().to_owned();
        let what = match (p.process.as_str(), p.own) {
            ("", true) => "this workspace's $RECUR_PORT".to_owned(),
            (process, true) => format!("{process} · $RECUR_PORT"),
            (process, false) => process.to_owned(),
        };
        let (line, color) = match &f {
            Some(f) if !f.error.is_empty() => (f.error.clone(), t.coral),
            Some(f) if f.reserved => (
                format!(
                    "localhost:{} here, as {} is left to this computer's own",
                    f.local, p.port
                ),
                t.emerald,
            ),
            Some(f) if p.port != 0 && f.local != p.port => (
                format!("localhost:{} here, where {} is taken", f.local, p.port),
                t.emerald,
            ),
            Some(f) => (format!("localhost:{} here", f.local), t.emerald),
            None if p.listening => ("not forwarded".to_owned(), t.faint),
            None => ("nothing listens there yet".to_owned(), t.faint),
        };
        let shown = match (p.port, &f) {
            (0, Some(f)) => f.local,
            (n, _) => n,
        };
        let sel = format!("term-port:{shown}:{line}");
        let url = local_url(&p.url).map(|(u, _)| u);
        let (open, stop) = (ws.clone(), ws);
        let action = |id: String, title: String, name: IconName, cx: &mut Context<Self>| {
            let sel = id.clone();
            (
                title,
                tab_strip_action(SharedString::from(id), false, false, cx)
                    .debug_selector(move || sel.clone())
                    .child(icon(name).size(px(13.))),
            )
        };
        let (open_title, open_btn) = action(
            format!("term-port-open:{shown}"),
            format!("Open localhost:{shown} in the browser"),
            IconName::Globe,
            cx,
        );
        let open_btn = open_btn.on_click(cx.guarded_listener(move |d, _, _, cx| {
            cx.stop_propagation();
            d.ports.ended.remove(&key);
            let url = url.clone();
            d.state.update(cx, |s, cx| s.open_port(&open, key, url, cx));
        }));
        let mut row = div()
            .debug_selector(move || sel.clone())
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(6.))
            .px(px(8.))
            .rounded(px(5.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(7.))
                            .child(text(shown.to_string()).mono().size(12.5).color(t.text))
                            .child(text(what).size(12.).color(t.muted).truncate()),
                    )
                    .child(text(line).size(11.).color(color).truncate()),
            );
        if f.is_some() {
            let (title, btn) = action(
                format!("term-port-stop:{shown}"),
                format!("Stop forwarding {shown}"),
                IconName::X,
                cx,
            );
            let btn = btn.on_click(cx.guarded_listener(move |d, _, _, cx| {
                cx.stop_propagation();
                d.ports.ended.insert(key);
                d.state.update(cx, |s, cx| s.stop_forward(&stop, key, cx));
                cx.notify();
            }));
            row = row.child(titled(
                SharedString::from(format!("term-port-stop-t:{shown}")),
                title,
                btn,
            ));
        }
        // Last, so that it is in one column.
        row.child(titled(
            SharedString::from(format!("term-port-open-t:{shown}")),
            open_title,
            open_btn,
        ))
    }
}
