//! Machines: remote control of this machine, the other machines this window shows, and each
//! one's own settings.

use std::time::Duration;

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, AppContext as _, ClipboardItem, Context, Div, Entity, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use recur_domain::Settings;
use recur_engine::view::loops::fallback_policies;
use recur_services::machines::{HostStatus, Machine, MachineState, PairingCode};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::style::{Tbtn, TbtnSize, button_label, tbtn};
use recur_ui::text::{Span, TextStyled, span, text};
use recur_ui::widgets::{ToastKind, settings_group, settings_groups};
use recur_ui::{IconName, icon};
use recur_view_core::toast;

use super::hosts::Flow;
use super::manager::ManagerPane;
use super::modal::labeled;
use crate::copy::{CopyEvent, CopyModal, There, copy_settings, this_machine};
use crate::field::{FieldEvent, FieldOpts};
use crate::nav::{MACHINE_NAV, Section};
use crate::style::{
    Head, InpStyle, Row, RowsCtx, code, copy, ctrl, danger_btn, desc, field_msg, hsla, inp, rows,
    status_head, tbtn_label, tog, tokens,
};
use crate::view::SettingsView;

pub(super) const ROWS: RowsCtx = RowsCtx {
    sides: true,
    in_group: true,
    more: false,
};
/// How often the page asks who connected and which codes were used.
const WATCH: Duration = Duration::from_secs(2);

/// The Manager is asked less often: it counts what it keeps.
const MANAGER_ROUNDS: u32 = 5;

/// Add a machine's ways: a pasted pairing link, an address and a code, or installing over ssh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AddWay {
    #[default]
    Link,
    Address,
    Ssh,
}

#[derive(Default)]
pub(crate) struct MachinesPane {
    status: Option<HostStatus>,
    /// A pairing code and the devices there were when it was made.
    code: Option<(PairingCode, usize)>,
    /// Pairing a phone.
    phone: bool,
    /// Asking for the address a phone opens.
    address: bool,
    pairing: bool,
    pair_error: String,
    /// "Your own or paid relay" is chosen, before it has an address.
    relay_own: bool,
    /// The device whose Revoke asks to confirm.
    revoking: String,
    pub(super) adding: bool,
    pub(super) add_error: String,
    /// The machine whose page shows.
    pub(super) open: String,
    /// Its section; `None` is Connection.
    section: Option<Section>,
    forgetting: bool,
    /// How Add a machine adds one.
    pub(super) way: AddWay,
    pub(super) add: Flow,
    pub(super) page: Flow,
    pub(super) detail: Option<Entity<SettingsView>>,
    pub(super) manager: ManagerPane,
}

impl MachinesPane {
    /// The version of this Recur.
    pub(super) fn app(&self) -> String {
        self.status
            .as_ref()
            .map(|s| s.app.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
impl MachinesPane {
    pub(crate) fn detail_for_spec(&self) -> Option<Entity<SettingsView>> {
        self.detail.clone()
    }
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// "just now", "5 min ago", "3 hours ago", "2 days ago".
pub(super) fn ago(ms: i64, now: i64) -> String {
    let n = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match (now - ms).max(0) / 60_000 {
        0 => "just now".into(),
        m if m < 60 => format!("{m} min ago"),
        m if m < 24 * 60 => n(m / 60, "hour"),
        m => n(m / (24 * 60), "day"),
    }
}

fn loopback(addr: &str) -> bool {
    addr.parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback())
}

/// A machine's state as its row and page show it.
fn state_head(m: &Machine, cx: &gpui_kit::App) -> Div {
    match &m.state {
        MachineState::Connected => status_head(Head::Ok, "Connected", cx),
        MachineState::Connecting => status_head(Head::Muted, "Connecting…", cx),
        MachineState::Offline(_) => status_head(Head::Bad, "Offline", cx),
        MachineState::Refused(_) => status_head(Head::Bad, "Refused", cx),
    }
}

pub(super) fn state_why(m: &Machine) -> Option<&str> {
    match &m.state {
        MachineState::Offline(e) | MachineState::Refused(e) => Some(e),
        _ => None,
    }
}

/// What the dot says of a machine in the list.
pub(super) fn dot(m: &Machine, unknown: bool, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    let c = match &m.state {
        _ if unknown => t.faint,
        MachineState::Connected => t.emerald,
        MachineState::Connecting => t.faint,
        MachineState::Offline(_) | MachineState::Refused(_) => t.coral,
    };
    div().flex_none().size(px(8.)).rounded_full().bg(hsla(c))
}

impl SettingsView {
    /// The machine these settings are of, when that is not this one.
    pub(crate) fn machine_name(&self, cx: &gpui_kit::App) -> Option<String> {
        let m = self.scope.as_ref()?;
        let machines = &self.vcx.state.read(cx).machines;
        machines
            .iter()
            .find(|x| x.key == m.key)
            .map(|x| x.name.clone())
    }

    /// Where a command runs: `in your terminal.`
    pub(crate) fn in_terminal(&self, cx: &gpui_kit::App) -> String {
        match self.machine_name(cx) {
            Some(name) => format!(" in a terminal on {name}."),
            None => " in your terminal.".to_string(),
        }
    }

    /// Follows this machine's listener and devices while the page shows.
    pub(crate) fn watch_host(&mut self, g: u64, cx: &mut Context<Self>) {
        self.machines.open.clear();
        self.refresh_manager(cx);
        self.refresh_hosts(cx);
        let host = self.vcx.services.this_machine.clone();
        cx.spawn(async move |this, cx| {
            let mut round = 0;
            loop {
                round += 1;
                let shown = this.read_with(cx, |this, cx| {
                    this.vcx.state.read(cx).view == recur_view_core::ViewName::Settings
                });
                if shown.is_ok_and(|s| !s) {
                    cx.background_executor().timer(WATCH).await;
                    if this
                        .read_with(cx, |this, _| this.fx.live("section", g))
                        .is_ok_and(|l| l)
                    {
                        continue;
                    }
                    return;
                }
                let status = host.status().await.ok();
                let live = this.update(cx, |this, cx| {
                    if !this.fx.live("section", g) {
                        return false;
                    }
                    if round % MANAGER_ROUNDS == 0 {
                        this.refresh_manager(cx);
                    }
                    let m = &mut this.machines;
                    let used = match (&m.code, &status) {
                        (Some((_, before)), Some(s)) => s.devices.len() > *before,
                        _ => false,
                    };
                    let expired = (m.code.as_ref()).is_some_and(|(c, _)| c.expires_at <= now_ms());
                    if used {
                        toast(ToastKind::Success, "Device paired", cx);
                    }
                    if used || expired {
                        this.machines.code = None;
                        this.machines.phone = false;
                    }
                    if this.machines.status != status || this.machines.code.is_some() || used {
                        this.machines.status = status;
                        cx.notify();
                    }
                    true
                });
                if !live.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(WATCH).await;
            }
        })
        .detach();
    }

    fn refresh_host(&mut self, cx: &mut Context<Self>) {
        let host = self.vcx.services.this_machine.clone();
        cx.spawn(async move |this, cx| {
            let status = host.status().await.ok();
            let _ = this.update(cx, |this, cx| {
                this.machines.status = status;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn machines_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.machines.open.clone();
        let machines = self.vcx.state.read(cx).machines.clone();
        if let Some(m) = machines.iter().find(|m| m.key == open) {
            return self.machine_page(m, window, cx);
        }
        settings_groups()
            .child(self.this_machine_group(window, cx))
            .children(self.devices_group(window, cx))
            .child(self.manager_group(&machines, window, cx))
            .child(self.other_machines_group(&machines, window, cx))
            .children(self.saves_group(&machines, window, cx))
            .into_any_element()
    }

    // ---- this machine ----

    fn this_machine_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let set = self.settings(cx).cloned().unwrap_or_default();
        let on = set.remote_control;
        let status = self.machines.status.clone().unwrap_or_default();
        let mut allow = copy(
            "remote-control",
            "Allow remote control",
            Some(vec![span(
                "Paired desktops and phones can use the projects here, terminals included. Only pair devices you would give ssh access to.",
            )]),
            cx,
        );
        if on {
            let head = match (&status.error, &status.listen, &status.node) {
                (Some(_), _, _) => status_head(Head::Bad, "Not listening", cx),
                (None, Some(_), Some(_)) => status_head(Head::Ok, "Ready to pair", cx),
                (None, Some(addr), None) => {
                    status_head(Head::Ok, format!("Listening on {addr}"), cx)
                }
                (None, None, _) => status_head(Head::Muted, "Starting…", cx),
            };
            allow = allow.child(div().mt(px(10.)).child(head));
            if let Some(e) = &status.error {
                let sel = format!("remote-error={e}");
                allow = allow.child(
                    field_msg("remote-error", e, Some(false), cx)
                        .debug_selector(move || sel.clone()),
                );
            }
        }
        let mut list = vec![Row::new().child(allow).child(ctrl().child(
            tog("tog-remote", "allow remote control", on, false, cx).on_click(cx.guarded_listener(
                move |this, _, _, cx| {
                    let m = &mut this.machines;
                    (m.code, m.phone) = (None, false);
                    m.pair_error.clear();
                    let save = this.patch(false, |s| s.remote_control = !on, cx);
                    cx.spawn(async move |this, cx| {
                        save.await;
                        let _ = this.update(cx, |this, cx| this.refresh_host(cx));
                    })
                    .detach();
                },
            )),
        ))];
        if on {
            list.push(self.pair_row(&status, window, cx));
            list.push(self.relay_row(&set, window, cx));
            list.push(self.address_row(&set.remote_listen, window, cx));
        }
        settings_group("grp-this-machine", "This machine")
            .blurb("Use the projects here from another desktop or a phone.")
            .child(rows(ROWS, list, window, cx))
            .into_any_element()
    }

    /// Which relay devices come through: n0's, one of the person's own, or none.
    fn relay_row(&mut self, set: &Settings, window: &mut Window, cx: &mut Context<Self>) -> Row {
        let saved = set.remote_relay.trim();
        let (off, own) = (
            saved == "off",
            self.machines.relay_own || !matches!(saved, "" | "off"),
        );
        let choice = |id: &'static str, label: &'static str, on: bool, cx: &mut Context<Self>| {
            let kind = if on { Tbtn::On } else { Tbtn::Default };
            tbtn(id, kind, TbtnSize::BASE, None, cx)
                .debug_selector(move || format!("btn:Relay {label}"))
                .child(button_label(label, 12., weight::MEDIUM))
        };
        let choices = div()
            .flex()
            .gap(px(6.))
            .child(
                choice("relay-n0", "n0 (free)", !own && !off, cx)
                    .on_click(cx.guarded_listener(|this, _, _, cx| this.pick_relay(Some(""), cx))),
            )
            .child(
                choice("relay-own", "Your own or paid relay", own && !off, cx)
                    .on_click(cx.guarded_listener(|this, _, _, cx| this.pick_relay(None, cx))),
            )
            .child(
                choice("relay-off", "Off", off && !own, cx).on_click(
                    cx.guarded_listener(|this, _, _, cx| this.pick_relay(Some("off"), cx)),
                ),
            );
        let says = match (own, off) {
            (true, _) => "Devices connect through your relay, end to end encrypted.",
            (false, true) => "Only ssh and Tailscale reach this machine.",
            (false, false) => {
                "Devices connect through n0's free relays, end to end encrypted. Nothing to set up on your network."
            }
        };
        let mut row = Row::stack()
            .child(copy("remote-relay", "Relay", Some(vec![span(says)]), cx))
            .child(choices);
        if own && !off {
            let url = if matches!(saved, "" | "off") {
                ""
            } else {
                saved
            };
            let url = self.bound_field("relay-url", url, FieldOpts::default(), window, cx);
            let token = &set.remote_relay_token;
            let token = self.bound_field("relay-token", token, FieldOpts::default(), window, cx);
            if let Some(f) = self.fields.get("relay-token") {
                f.set_masked(true, window, cx);
            }
            let t = tokens(cx);
            row = row
                .child(
                    div()
                        .flex()
                        .gap(px(10.))
                        .w_full()
                        .min_w_0()
                        .child(
                            labeled(
                                "Relay address",
                                "inp:Relay address",
                                inp(
                                    &url,
                                    &"https://relay.example.com".into(),
                                    InpStyle::BASE,
                                    window,
                                    cx,
                                ),
                                cx,
                            )
                            .flex_1(),
                        )
                        .child(
                            labeled(
                                "Token, if it needs one",
                                "inp:Relay token",
                                inp(&token, &"".into(), InpStyle::BASE, window, cx),
                                cx,
                            )
                            .w(px(200.))
                            .flex_none(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().child(
                            text("Buy one at iroh.computer, or run iroh-relay yourself. Changing it means paired devices pair again.")
                                .size(12.)
                                .leading(1.45)
                                .color(t.muted),
                        ))
                        .child(
                            tbtn_label("relay-buy", "iroh.computer", false, cx)
                                .debug_selector(|| "btn:iroh.computer".into())
                                .on_click(|_, _, cx| {
                                    recur_content::links::open_external_url(
                                        "https://iroh.computer",
                                        cx,
                                    )
                                }),
                        ),
                );
        }
        row
    }

    /// n0's relays (`""`), none (`"off"`), or one of the person's own (`None`), which is saved
    /// once it has an address.
    fn pick_relay(&mut self, relay: Option<&'static str>, cx: &mut Context<Self>) {
        self.machines.relay_own = relay.is_none();
        if let Some(r) = relay {
            self.save_relay(move |s| s.remote_relay = r.to_owned(), cx);
        }
        cx.notify();
    }

    /// Saves a change of the relay, which the listener follows.
    fn save_relay(
        &mut self,
        f: impl FnOnce(&mut Settings) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let m = &mut self.machines;
        (m.code, m.phone) = (None, false);
        let save = self.patch(false, f, cx);
        cx.spawn(async move |this, cx| {
            save.await;
            let _ = this.update(cx, |this, cx| this.refresh_host(cx));
        })
        .detach();
    }

    fn address_row(&mut self, saved: &str, window: &mut Window, cx: &mut Context<Self>) -> Row {
        let field = self.bound_field("remote-listen", saved, FieldOpts::default(), window, cx);
        let spans = vec![span(if saved.is_empty() || loopback(saved) {
            "Only for Tailscale. Enter this machine's tailnet address and devices on your tailnet connect to it directly."
        } else {
            "Devices on your tailnet connect here directly."
        })];
        Row::stack()
            .child(copy("remote-listen", "Tailscale address", Some(spans), cx))
            .child(
                div()
                    .flex()
                    .w_full()
                    .debug_selector(|| "inp:Remote control address".into())
                    .child(inp(
                        &field,
                        &"100.101.102.103:7391".into(),
                        InpStyle::BASE,
                        window,
                        cx,
                    )),
            )
    }

    fn pair_row(
        &mut self,
        status: &HostStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Row {
        if let Some((code, _)) = self.machines.code.clone() {
            return self.code_row(&code, status, window, cx);
        }
        let ready = status.listen.is_some() && !self.machines.pairing;
        let c = copy(
            "pair",
            "Pair a device",
            Some(vec![span("Creates a one-time link, valid for 10 minutes.")]),
            cx,
        );
        let error = Some(self.machines.pair_error.clone()).filter(|e| !e.is_empty());
        let website = status.node.is_some();
        if self.machines.address {
            let field = self.field("pair-url", FieldOpts::default(), window, cx);
            let addr = status.listen.clone().unwrap_or_default();
            let spans = if website {
                vec![span(
                    "The https address from tailscale serve for this machine. The phone then opens the page this machine serves, not Recur's website.",
                )]
            } else if loopback(&addr) {
                let port = addr.rsplit(':').next().unwrap_or("7391").to_string();
                vec![
                    span("A phone needs an address it can open. With Tailscale on both, run "),
                    code(format!("tailscale serve --bg {port}"), cx),
                    span(" and enter the https address it prints."),
                ]
            } else {
                vec![span(
                    "The https address from tailscale serve that the phone opens. Leave it blank to use this machine's address, but then the phone gets no notifications.",
                )]
            };
            let empty = self.field_value("pair-url", cx).trim().is_empty();
            let off = !ready || (empty && (website || loopback(&addr)));
            let mut row =
                Row::stack()
                    .child(copy("pair-url", "Pair a phone", Some(spans), cx))
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .gap(px(8.))
                            .w_full()
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .debug_selector(|| "inp:Address for phones".into())
                                    .child(inp(
                                        &field,
                                        &"https://mini.tailnet.ts.net".into(),
                                        InpStyle::BASE,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(
                                tbtn_label("pair-go", "Show code", off, cx)
                                    .h_auto()
                                    .debug_selector(|| "btn:Show code".into())
                                    .when(!off, |d| {
                                        d.on_click(cx.guarded_listener(|this, _, _, cx| {
                                            this.pair("phone", cx)
                                        }))
                                    }),
                            )
                            .child(
                                tbtn_label("pair-cancel", "Cancel", false, cx)
                                    .h_auto()
                                    .debug_selector(|| "btn:Cancel pairing".into())
                                    .on_click(cx.guarded_listener(|this, _, _, cx| {
                                        this.machines.phone = false;
                                        this.machines.address = false;
                                        this.machines.pair_error.clear();
                                        cx.notify();
                                    })),
                            ),
                    );
            if let Some(e) = error {
                row = row.child(field_msg("pair-error", &e, Some(false), cx));
            }
            return row;
        }
        Row::new()
            .child(c.when_some(error, |d, e| {
                d.child(field_msg("pair-error", &e, Some(false), cx))
            }))
            .child(
                ctrl()
                    .gap(px(8.))
                    .child(
                        tbtn_label("pair-desktop", "Pair a desktop", !ready, cx)
                            .debug_selector(|| "btn:Pair a desktop".into())
                            .when(ready, |d| {
                                d.on_click(
                                    cx.guarded_listener(|this, _, _, cx| this.pair("desktop", cx)),
                                )
                            }),
                    )
                    .child(
                        tbtn_label("pair-phone", "Pair a phone", !ready, cx)
                            .debug_selector(|| "btn:Pair a phone".into())
                            .when(ready, |d| {
                                d.on_click(cx.guarded_listener(move |this, _, window, cx| {
                                    this.machines.phone = true;
                                    if website {
                                        this.pair("phone", cx);
                                    } else {
                                        this.ask_address(window, cx);
                                    }
                                }))
                            }),
                    ),
            )
    }

    fn code_row(
        &mut self,
        pc: &PairingCode,
        status: &HostStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Row {
        let t = tokens(cx);
        let left = ((pc.expires_at - now_ms()) / 60_000).max(0);
        let expires = match left {
            0 => "Expires in less than a minute.".to_string(),
            n => format!("Expires in {} min.", n + 1),
        };
        let phone = self.machines.phone;
        let listen = status.listen.clone().unwrap_or_default();
        let website = pc.link.as_ref().is_some_and(|l| l.contains("&host="));
        // A desktop pastes the link, which holds the code.
        let paste = !phone && pc.link.is_some();
        let spans: Vec<Span> = if paste {
            vec![span(
                "On the other desktop, open Settings > Machines > Add a machine and paste this link. It works once.",
            )]
        } else if phone && website {
            vec![span(
                "Scan it with the phone's camera. On an iPhone, add Recur to the home screen first, open it from there and tap Scan QR code.",
            )]
        } else if phone {
            vec![span(
                "Scan it with the phone's camera, or open the address and enter the code. On an iPhone, add Recur to the home screen first and enter the code there.",
            )]
        } else if loopback(&listen) {
            vec![
                span("On the other desktop, open Settings > Machines and add "),
                code(format!("ssh://{}", status.name), cx),
                span(" (or the name you use for this machine with ssh), with this code."),
            ]
        } else {
            vec![
                span("On the other desktop, open Settings > Machines and add "),
                code(format!("ws://{listen}"), cx),
                span(" with this code."),
            ]
        };
        let shown = pc.code.clone();
        let sel = format!("pair-code={shown}");
        let copied = pc.link.clone().unwrap_or_else(|| shown.clone());
        let copy_label = if pc.link.is_some() {
            "Copy link"
        } else {
            "Copy code"
        };
        let mut block = div().flex().flex_col().gap(px(8.));
        block = match (&pc.link, paste) {
            (Some(link), true) => block.child(
                div().debug_selector(move || sel.clone()).child(
                    text(short_link(link))
                        .id("pair-link")
                        .mono()
                        .size(12.)
                        .leading(1.45)
                        .color(t.text)
                        .break_anywhere(),
                ),
            ),
            _ => block.child(
                div().debug_selector(move || sel.clone()).child(
                    text(shown)
                        .mono()
                        .size(24.)
                        .weight(weight::SEMIBOLD)
                        .tracking(0.06)
                        .leading(1.2)
                        .color(t.text),
                ),
            ),
        };
        block = block.child(text(expires).size(12.).color(t.muted));
        if let Some(link) = pc.link.as_ref().filter(|_| !paste) {
            block = block.child(
                text(short_link(link))
                    .id("pair-link")
                    .mono()
                    .size(11.5)
                    .color(t.muted)
                    .break_anywhere(),
            );
            if phone && link.starts_with("http://") {
                block = block.child(
                    text("This address is not https, so the phone gets no notifications.")
                        .size(12.)
                        .color(t.muted),
                );
            }
        }
        block = block.child(
            div()
                .flex()
                .gap(px(8.))
                .mt(px(2.))
                .child(
                    tbtn_label("pair-copy", copy_label, false, cx)
                        .debug_selector(|| "btn:Copy pairing".into())
                        .on_click(cx.guarded_listener(move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                            toast(ToastKind::Success, "Copied", cx);
                        })),
                )
                .child(
                    tbtn_label("pair-done", "Done", false, cx)
                        .debug_selector(|| "btn:Done pairing".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.code = None;
                            this.machines.phone = false;
                            cx.notify();
                        })),
                )
                .when(phone && website, |d| {
                    d.child(
                        tbtn_label("pair-own", "Use a Tailscale address…", false, cx)
                            .debug_selector(|| "btn:Use a Tailscale address".into())
                            .on_click(cx.guarded_listener(|this, _, window, cx| {
                                this.machines.code = None;
                                this.ask_address(window, cx);
                            })),
                    )
                }),
        );
        let _ = window;
        Row::stack()
            .child(copy(
                "pair",
                if phone {
                    "Pair a phone"
                } else {
                    "Pair a desktop"
                },
                Some(spans),
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(20.))
                    .when(!pc.qr.is_empty(), |d| d.child(qr(&pc.qr)))
                    .child(block.flex_1().min_w_0()),
            )
    }

    fn ask_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = self.field("pair-url", FieldOpts::default(), window, cx);
        window.focus(&gpui_kit::Focusable::focus_handle(field.read(cx), cx), cx);
        self.machines.address = true;
        self.machines.pair_error.clear();
        cx.notify();
    }

    /// Shows a one-time code for a `desktop` or a `phone`.
    pub fn pair(&mut self, kind: &'static str, cx: &mut Context<Self>) {
        let url = self.field_value("pair-url", cx).trim().to_string();
        let url = (kind == "phone" && self.machines.address && !url.is_empty()).then_some(url);
        let m = &mut self.machines;
        m.pairing = true;
        m.pair_error.clear();
        let before = m.status.as_ref().map_or(0, |s| s.devices.len());
        cx.notify();
        let host = self.vcx.services.this_machine.clone();
        cx.spawn(async move |this, cx| {
            let res = host.pair(kind, url.as_deref()).await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.machines;
                m.pairing = false;
                match res {
                    Ok(code) => {
                        m.code = Some((code, before));
                        m.address = false;
                    }
                    Err(e) => m.pair_error = e.message,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn devices_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.machines.status.clone()?;
        if status.devices.is_empty() {
            return None;
        }
        let now = now_ms();
        let mut list = Vec::new();
        for d in status.devices {
            let kind = if d.kind == "phone" {
                "Phone"
            } else {
                "Desktop"
            };
            let line = format!("{kind} · last seen {}", ago(d.last_seen, now));
            let asking = self.machines.revoking == d.id;
            let (id, name) = (d.id.clone(), d.name.clone());
            let controls = if asking {
                let yes = id.clone();
                ctrl()
                    .gap(px(8.))
                    .child(
                        danger_btn(
                            SharedString::from(format!("revoke-yes:{id}")),
                            true,
                            false,
                            cx,
                        )
                        .debug_selector(|| "btn:Yes, revoke".into())
                        .aria_label(format!("Revoke {name}"))
                        .on_click(
                            cx.guarded_listener(move |this, _, _, cx| this.revoke(yes.clone(), cx)),
                        )
                        .child(button_label("Revoke", 12., weight::MEDIUM)),
                    )
                    .child(
                        tbtn_label(
                            SharedString::from(format!("revoke-no:{id}")),
                            "Cancel",
                            false,
                            cx,
                        )
                        .debug_selector(|| "btn:Cancel revoke".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.revoking.clear();
                            cx.notify();
                        })),
                    )
            } else {
                let sel = format!("btn:Revoke {name}");
                let ask = id.clone();
                ctrl().child(
                    tbtn_label(
                        SharedString::from(format!("revoke:{id}")),
                        "Revoke",
                        false,
                        cx,
                    )
                    .debug_selector(move || sel.clone())
                    .aria_label(format!("Revoke {name}"))
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        this.machines.revoking.clone_from(&ask);
                        cx.notify();
                    })),
                )
            };
            let line = if asking {
                "It is disconnected right away and has to be paired again.".to_string()
            } else {
                line
            };
            list.push(
                Row::new()
                    .id(format!("device:{name}"))
                    .child(copy(
                        &format!("device:{id}"),
                        name,
                        Some(vec![span(line)]),
                        cx,
                    ))
                    .child(controls),
            );
        }
        Some(
            settings_group("grp-devices", "Paired devices")
                .child(rows(ROWS, list, window, cx))
                .into_any_element(),
        )
    }

    fn revoke(&mut self, id: String, cx: &mut Context<Self>) {
        self.machines.revoking.clear();
        let host = self.vcx.services.this_machine.clone();
        cx.spawn(async move |this, cx| {
            recur_view_core::call(cx, host.revoke(&id), "Could not revoke the device").await;
            let _ = this.update(cx, |this, cx| this.refresh_host(cx));
        })
        .detach();
        cx.notify();
    }

    // ---- other machines ----

    fn other_machines_group(
        &mut self,
        machines: &[Machine],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = tokens(cx);
        let manager = machines.iter().find(|m| m.manager).map(|m| m.name.clone());
        let away = machines.iter().any(|m| m.manager && !m.connected());
        let mut list = self.conflict_rows(cx);
        for m in machines.iter().filter(|m| !m.manager && !m.sandbox) {
            let (key, name) = (m.key.clone(), m.name.clone());
            let refused = matches!(m.state, MachineState::Refused(_));
            // Its own state is not known then, and the Manager's is above.
            let unknown = away && !m.via.is_empty();
            let state = match &m.state {
                _ if unknown => "unknown while the Manager is offline",
                MachineState::Connected => "connected",
                MachineState::Connecting => "connecting…",
                MachineState::Offline(_) => "offline",
                MachineState::Refused(_) => "refused",
            };
            let mut about = div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(dot(m, unknown, cx))
                        .child(crate::style::title(name.clone(), cx)),
                )
                .child(desc(
                    SharedString::from(format!("machine:{key}:desc")),
                    match (m.dialed, manager.is_some() && m.via.is_empty()) {
                        (true, _) => vec![span(format!("connects to this machine · {state}"))],
                        (_, direct) => vec![
                            span(m.target.clone()).mono().size(11.5),
                            span(format!(" · {state}")),
                            span(if direct { " directly" } else { "" }),
                            span(match self.version_of(m, cx) {
                                Some(n) if n.app => {
                                    format!(" · Recur {}, newer than this app", m.app)
                                }
                                Some(_) => format!(" · Recur {}", m.app),
                                None => String::new(),
                            }),
                        ],
                    },
                    cx,
                ));
            if let Some(why) = state_why(m).filter(|_| !unknown) {
                let why = why.to_string();
                let sel = format!("machine-why={why}");
                about = about.child(
                    div().mt(px(4.)).debug_selector(move || sel.clone()).child(
                        text(why)
                            .id(SharedString::from(format!("machine:{key}:why")))
                            .size(12.)
                            .leading(1.4)
                            .color(if refused { t.coral } else { t.muted }),
                    ),
                );
            }
            let (retry, page) = (key.clone(), key.clone());
            let sel = format!("btn:Open {name}");
            let controls = ctrl()
                .gap(px(8.))
                .when(
                    matches!(m.state, MachineState::Offline(_)) && !unknown,
                    |d| {
                        d.child(
                            tbtn_label(
                                SharedString::from(format!("retry:{key}")),
                                "Retry",
                                false,
                                cx,
                            )
                            .debug_selector(|| "btn:Retry".into())
                            .aria_label(format!("Retry {name}"))
                            .on_click(cx.guarded_listener(
                                move |this, _, _, _| this.vcx.services.machines.retry(&retry),
                            )),
                        )
                    },
                )
                .child(
                    tbtn_label(
                        SharedString::from(format!("open:{key}")),
                        "Settings",
                        false,
                        cx,
                    )
                    .debug_selector(move || sel.clone())
                    .aria_label(format!("Settings of {name}"))
                    .on_click(cx.guarded_listener(
                        move |this, _, window, cx| this.open_machine(&page, window, cx),
                    )),
                );
            list.push(
                Row::new()
                    .id(format!("machine:{name}"))
                    .child(about)
                    .child(controls),
            );
        }
        let status = self.add_status(cx);
        let sel = format!("add-status={}", status.clone().unwrap_or_default());
        list.push(
            Row::new()
                .id("add-machine")
                .child(
                    copy(
                        "machine-add",
                        "Add a machine",
                        Some(vec![span(status.unwrap_or_else(|| {
                            "Pair one that already runs Recur, or install it over ssh.".to_owned()
                        }))]),
                        cx,
                    )
                    .debug_selector(move || sel.clone()),
                )
                .child(
                    ctrl().child(
                        tbtn_label("machine-add-open", "Add machine…", false, cx)
                            .debug_selector(|| "btn:Add machine…".into())
                            .on_click(cx.guarded_listener(|this, _, window, cx| {
                                this.open_add_machine(window, cx)
                            })),
                    ),
                ),
        );
        let blurb = match &manager {
            Some(name) => format!("Machines that {name} manages. Their projects and chats appear in the sidebar."),
            None => "Their projects and chats appear in the sidebar, and their agents keep working when you close Recur.".to_owned(),
        };
        settings_group("grp-machines", "Machines")
            .blurb(blurb)
            .child(rows(ROWS, list, window, cx))
            .into_any_element()
    }

    pub(super) fn add_machine(&mut self, cx: &mut Context<Self>) {
        let (target, pairing) = match self.machines.way {
            AddWay::Link => (self.field_value("machine-link", cx), String::new()),
            _ => (
                self.field_value("machine-target", cx),
                self.field_value("machine-code", cx),
            ),
        };
        let (target, pairing) = (target.trim().to_string(), pairing.trim().to_string());
        // An address needs a code; a link holds one, and adding says what is wrong with one.
        let link = target.contains('#') || self.machines.way == AddWay::Link;
        if self.machines.adding || target.is_empty() || (pairing.is_empty() && !link) {
            return;
        }
        self.machines.adding = true;
        self.machines.add_error.clear();
        cx.notify();
        let machines = self.vcx.services.machines.clone();
        cx.spawn(async move |this, cx| {
            let res = machines.add(&target, &pairing).await;
            let _ = this.update(cx, |this, cx| {
                this.machines.adding = false;
                // Its services may be new ones.
                this.machines.detail = None;
                match res {
                    Ok(m) => {
                        for k in ["machine-link", "machine-target", "machine-code"] {
                            this.field_rewrite(k, String::new());
                        }
                        toast(ToastKind::Success, format!("{} added", m.name), cx);
                        this.drop_form(super::modal::Form::AddMachine, cx);
                        this.reload_machines(cx);
                    }
                    Err(e) => this.machines.add_error = e.message,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows what the list changed to, before the event that says so.
    pub(super) fn reload_machines(&mut self, cx: &mut Context<Self>) {
        let list = self.vcx.services.machines.list();
        self.vcx.state.update(cx, |s, cx| {
            s.machines = list;
            cx.notify();
        });
    }

    // ---- one machine ----

    pub fn open_machine(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let m = &mut self.machines;
        m.open = key.to_string();
        m.section = None;
        m.forgetting = false;
        m.detail = None;
        self.open_flow(key, cx);
        self.main_scroll.set_offset(Default::default());
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn close_machine(&mut self, cx: &mut Context<Self>) {
        self.machines.open.clear();
        self.machines.section = None;
        self.machines.detail = None;
        self.main_scroll.set_offset(Default::default());
        cx.notify();
    }

    fn machine_page(
        &mut self,
        m: &Machine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = tokens(cx);
        if self.machines.detail.is_none()
            && let Some(services) = self.vcx.services.machines.services(&m.key)
        {
            let (vcx, key, section) = (self.vcx.clone(), m.key.clone(), self.machines.section);
            self.machines.detail = Some(
                cx.new(|cx| SettingsView::of_machine(&vcx, &key, services, section, window, cx)),
            );
        }
        if self.machines.section.is_some() {
            return match &self.machines.detail {
                Some(detail) if m.connected() => detail.clone().into_any_element(),
                _ => div()
                    .debug_selector(|| "machine-settings:offline".into())
                    .child(
                        text("Its settings show here once it is connected.")
                            .size(12.5)
                            .color(t.muted),
                    )
                    .into_any_element(),
            };
        }
        let manager = (!m.via.is_empty()).then(|| {
            let machines = &self.vcx.state.read(cx).machines;
            let via = machines.iter().find(|x| x.key == m.via);
            via.map(|x| x.name.clone()).unwrap_or_default()
        });
        let name = self.bound_field("machine-name", &m.name, FieldOpts::default(), window, cx);
        let mut connection = div()
            .flex_1()
            .min_w_0()
            .child(state_head(m, cx))
            .child(desc(
                "machine-conn:addr",
                match m.dialed {
                    true => vec![span("It connects to this machine.")],
                    false => vec![span(m.target.clone()).mono().size(11.5)],
                },
                cx,
            ));
        if let Some(why) = state_why(m) {
            let sel = format!("machine-why={why}");
            connection = connection.child(
                field_msg("machine-why", why, Some(false), cx).debug_selector(move || sel.clone()),
            );
        }
        let retry = m.key.clone();
        let mut first = Row::new().child(connection);
        if matches!(m.state, MachineState::Offline(_)) {
            first = first.child(
                ctrl().child(
                    tbtn_label("machine-retry", "Retry", false, cx)
                        .debug_selector(|| "btn:Retry".into())
                        .on_click(cx.guarded_listener(move |this, _, _, _| {
                            this.vcx.services.machines.retry(&retry)
                        })),
                ),
            );
        }
        let mut list = vec![
            first,
            Row::new()
                .child(copy(
                    "machine-name",
                    "Name",
                    Some(vec![span(match manager.as_deref() {
                        Some(name) => format!("Shown in every app that uses {name}."),
                        None => "Shown in the sidebar.".to_owned(),
                    })]),
                    cx,
                ))
                .child(
                    ctrl().w(px(220.)).child(
                        div()
                            .flex()
                            .w_full()
                            .debug_selector(|| "inp:Machine name".into())
                            .child(inp(
                                &name,
                                &"".into(),
                                InpStyle {
                                    family_ui: true,
                                    ..InpStyle::BASE
                                },
                                window,
                                cx,
                            )),
                    ),
                ),
        ];
        if !m.target.starts_with("ssh://") {
            let ssh = self.bound_field("machine-ssh", &m.ssh, FieldOpts::default(), window, cx);
            list.push(
                Row::new()
                    .child(copy(
                        "machine-ssh",
                        "SSH name",
                        Some(vec![span(
                            "Lets editors that work over ssh open its folders. Leave it blank to hide that option.",
                        )]),
                        cx,
                    ))
                    .child(
                        ctrl().w(px(220.)).child(
                            div()
                                .flex()
                                .w_full()
                                .debug_selector(|| "inp:SSH name".into())
                                .child(inp(&ssh, &"user@mini".into(), InpStyle::BASE, window, cx)),
                        ),
                    ),
            );
        }
        let mut recur: Vec<Row> = self.version_row(m, cx).into_iter().collect();
        recur.extend(self.copy_row(m, cx));
        recur.extend(self.saving_row(m, cx));
        let mut danger: Vec<Row> = self.uninstall_row(m, cx).into_iter().collect();
        if !m.manager {
            danger.push(self.forget_row(m, manager.as_deref(), cx));
        }
        let group = |id: &'static str,
                     title: &'static str,
                     list: Vec<Row>,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            (!list.is_empty())
                .then(|| settings_group(id, title).child(rows(ROWS, list, window, cx)))
        };
        settings_groups()
            .children(group("grp-connection", "Connection", list, window, cx))
            .children(group("grp-recur", "Recur", recur, window, cx))
            .children(group("grp-danger", "Danger zone", danger, window, cx))
            .into_any_element()
    }

    /// The open machine's sections, in place of the nav.
    pub(crate) fn machine_nav(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<Vec<(SharedString, Vec<recur_ui::set::NavEntry>)>> {
        let m = self.open_machine_row(cx)?;
        let me = cx.entity().downgrade();
        let back = recur_ui::set::NavEntry {
            key: "machine-back".into(),
            label: "All settings".into(),
            icon: IconName::ChevronLeft,
            on: false,
            on_click: std::rc::Rc::new({
                let me = me.clone();
                move |_, cx| {
                    let _ = me.update(cx, |this, cx| this.close_machine(cx));
                }
            }),
        };
        let items = MACHINE_NAV
            .into_iter()
            .map(|(s, label, icon)| {
                let me = me.clone();
                recur_ui::set::NavEntry {
                    key: format!("machine-{label}").into(),
                    label: label.into(),
                    icon,
                    on: self.machines.section == s,
                    on_click: std::rc::Rc::new(move |window, cx| {
                        let _ = me.update(cx, |this, cx| this.show_machine_section(s, window, cx));
                    }),
                }
            })
            .collect();
        Some(vec![("".into(), vec![back]), (m.name.into(), items)])
    }

    /// The header of the open machine's section.
    pub(crate) fn machine_section_label(&self, cx: &gpui_kit::App) -> Option<&'static str> {
        self.open_machine_row(cx)?;
        MACHINE_NAV
            .iter()
            .find(|x| x.0 == self.machines.section)
            .map(|x| x.1)
    }

    fn open_machine_row(&self, cx: &gpui_kit::App) -> Option<Machine> {
        if self.scope.is_some() || self.section(cx) != Some(Section::Machines) {
            return None;
        }
        let machines = &self.vcx.state.read(cx).machines;
        machines
            .iter()
            .find(|m| m.key == self.machines.open)
            .cloned()
    }

    fn show_machine_section(
        &mut self,
        s: Option<Section>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.machines.section = s;
        if let Some(d) = &self.machines.detail {
            d.update(cx, |d, cx| d.set_scope_section(s, window, cx));
        }
        self.main_scroll.set_offset(Default::default());
        cx.notify();
    }

    fn copy_row(&mut self, m: &Machine, cx: &mut Context<Self>) -> Option<Row> {
        let detail = self.machines.detail.clone().filter(|_| m.connected())?;
        let ready = detail.read(cx).settings(cx).is_some() && self.settings(cx).is_some();
        let label = format!("Copy settings from {}…", this_machine());
        Some(
            Row::new()
                .child(copy(
                    "machine-copy",
                    "Copy settings",
                    Some(vec![span(format!(
                        "Copies models, workflows, pull requests, MCP servers, skills and limits from {}. This is a one-time copy: later changes are not synced.",
                        this_machine()
                    ))]),
                    cx,
                ))
                .child(
                    ctrl().child(
                        tbtn_label("machine-copy", label, !ready, cx)
                            .debug_selector(|| "btn:Copy settings".into())
                            .when(ready, |d| {
                                d.on_click(cx.guarded_listener(move |this, _, window, cx| {
                                    this.open_copy(window, cx)
                                }))
                            }),
                    ),
                ),
        )
    }

    fn open_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.machines.detail.clone() else {
            return;
        };
        let (Some(from), Some(to)) = (
            self.settings(cx).cloned(),
            detail.read(cx).settings(cx).cloned(),
        ) else {
            return;
        };
        let name = self
            .open_machine_row(cx)
            .map(|m| m.name)
            .unwrap_or_default();
        let place = format!("{}~", self.machines.open);
        let state = self.vcx.state.read(cx);
        let mut providers: Vec<String> = (state.peek_model_catalog_on(&place))
            .iter()
            .map(|m| m.provider.clone())
            .collect();
        providers.dedup();
        let known = state.known(&place).map(|k| k.known.policies.as_slice());
        let policies = (fallback_policies().into_iter().map(|p| p.id))
            .chain(known.unwrap_or_default().iter().map(|p| p.id.clone()))
            .collect();
        let there = There {
            providers,
            policies,
        };
        let modal = cx.new(|cx| CopyModal::new(from.clone(), to, name, there.clone(), cx));
        let sub = cx.guarded_subscribe_in(&modal, window, move |this, _, ev, window, cx| {
            if let CopyEvent::Copy(groups) = ev {
                let (from, groups, there) = (from.clone(), groups.clone(), there.clone());
                detail.update(cx, |d, cx| {
                    d.patch(false, |s| *s = copy_settings(&from, s, &groups, &there), cx)
                        .detach()
                });
            }
            cx.set_global(crate::ModalSlot(None));
            window.focus(&this.focus, cx);
            cx.notify();
        });
        self._subs.push(sub);
        let focus = gpui_kit::Focusable::focus_handle(modal.read(cx), cx);
        window.focus(&focus, cx);
        cx.set_global(crate::ModalSlot(Some(modal.into())));
    }

    fn forget_row(&mut self, m: &Machine, manager: Option<&str>, cx: &mut Context<Self>) -> Row {
        let asking = self.machines.forgetting;
        let key = m.key.clone();
        let controls = if asking {
            ctrl()
                .gap(px(8.))
                .child(
                    danger_btn("forget-yes", true, false, cx)
                        .debug_selector(|| "btn:Yes, forget".into())
                        .on_click(
                            cx.guarded_listener(move |this, _, _, cx| this.forget(key.clone(), cx)),
                        )
                        .child(button_label("Forget", 12., weight::MEDIUM)),
                )
                .child(
                    tbtn_label("forget-no", "Cancel", false, cx)
                        .debug_selector(|| "btn:Cancel forget".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.machines.forgetting = false;
                            cx.notify();
                        })),
                )
        } else {
            ctrl().child(
                danger_btn("forget", false, false, cx)
                    .debug_selector(|| "btn:Forget".into())
                    .on_click(cx.guarded_listener(|this, _, _, cx| {
                        this.machines.forgetting = true;
                        cx.notify();
                    }))
                    .child(icon(IconName::Trash).size(px(13.)))
                    .child(button_label("Forget machine", 12., weight::MEDIUM)),
            )
        };
        Row::new()
            .danger()
            .child(copy(
                "forget",
                "Forget this machine",
                Some(vec![span(format!(
                    "Removes it from {}. Nothing on {} is deleted, and its agents keep running.{}",
                    manager.unwrap_or("this machine"),
                    m.name,
                    if m.dialed {
                        " It comes back if it is still allowed to connect here."
                    } else {
                        " It still lists this device as paired until you revoke it there."
                    },
                ))]),
                cx,
            ))
            .child(controls)
    }

    fn forget(&mut self, key: String, cx: &mut Context<Self>) {
        self.close_machine(cx);
        let machines = self.vcx.services.machines.clone();
        cx.spawn(async move |this, cx| {
            let gone =
                recur_view_core::call(cx, machines.forget(&key), "Could not forget the machine")
                    .await;
            let _ = this.update(cx, |this, cx| {
                if gone.is_some() {
                    toast(ToastKind::Success, "Machine forgotten", cx);
                }
                this.reload_machines(cx);
            });
        })
        .detach();
    }

    /// The page's fields.
    pub(crate) fn machines_field(
        &mut self,
        key: &str,
        ev: FieldEvent,
        value: String,
        cx: &mut Context<Self>,
    ) {
        match (key, ev) {
            ("relay-url", FieldEvent::Change) => {
                let v = value.trim().to_string();
                self.machines.relay_own = true;
                self.save_relay(move |s| s.remote_relay = v, cx);
            }
            ("relay-token", FieldEvent::Change) => {
                let v = value.trim().to_string();
                self.save_relay(move |s| s.remote_relay_token = v, cx);
            }
            ("remote-listen", FieldEvent::Change) => {
                let v = value.trim().to_string();
                let save = self.patch(false, move |s| s.remote_listen = v, cx);
                cx.spawn(async move |this, cx| {
                    save.await;
                    let _ = this.update(cx, |this, cx| this.refresh_host(cx));
                })
                .detach();
            }
            ("pair-url", FieldEvent::Input) => self.machines.pair_error.clear(),
            ("machine-link" | "machine-target" | "machine-code", FieldEvent::Input) => {
                self.machines.add_error.clear()
            }
            ("manager-target" | "manager-code", FieldEvent::Input) => {
                self.machines.manager.error.clear()
            }
            ("machine-name", FieldEvent::Change) => self.rename_machine(value, cx),
            ("machine-ssh", FieldEvent::Change) => {
                let key = self.machines.open.clone();
                let machines = self.vcx.services.machines.clone();
                cx.spawn(async move |this, cx| {
                    let set = machines.set_ssh(&key, &value);
                    recur_view_core::call(cx, set, "Could not save the ssh name").await;
                    let _ = this.update(cx, |this, cx| this.reload_machines(cx));
                })
                .detach();
            }
            _ => {}
        }
    }

    fn rename_machine(&mut self, name: String, cx: &mut Context<Self>) {
        let key = self.machines.open.clone();
        let machines = self.vcx.services.machines.clone();
        cx.spawn(async move |this, cx| {
            recur_view_core::call(
                cx,
                machines.rename(&key, &name),
                "Could not rename the machine",
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                let saved = machines.list().into_iter().find(|m| m.key == key);
                if let Some(m) = saved {
                    this.field_rewrite("machine-name", m.name);
                }
                this.reload_machines(cx);
            });
        })
        .detach();
    }

    /// Another machine's own settings, by its section.
    pub(crate) fn machine_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        if self.settings(cx).is_none() {
            return div()
                .child(
                    text("Reading its settings…")
                        .size(12.5)
                        .color(tokens(cx).muted),
                )
                .into_any_element();
        }
        if self.section(cx) != Some(Section::Agent) {
            let section = self.section(cx);
            return super::pane(self, section, window, cx);
        }
        let github = self.github_group(window, cx);
        let providers = self.providers_pane(window, cx);
        settings_groups()
            .child(providers)
            .child(github)
            .into_any_element()
    }

    fn github_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let login = self.scope.as_ref().and_then(|m| m.github.clone());
        let signed_in = matches!(&login, Some(Ok(l)) if !l.trim().is_empty());
        let head = match &login {
            None => status_head(Head::Muted, "Checking…", cx),
            Some(Ok(l)) if signed_in => {
                status_head(Head::Ok, format!("Signed in as {}", l.trim()), cx)
            }
            Some(_) => status_head(Head::Bad, "Not signed in", cx),
        };
        let mut col = div().flex().flex_col().gap(px(10.)).w_full().child(head);
        if login.is_some() && !signed_in {
            col = col.child(desc(
                "github-desc",
                vec![
                    span("Run "),
                    code("gh auth login", cx),
                    span(self.in_terminal(cx)),
                ],
                cx,
            ));
        }
        settings_group("grp-github", "GitHub")
            .child(rows(ROWS, vec![Row::stack().child(col)], window, cx))
            .into_any_element()
    }
}

/// A QR code, dark on light whatever the theme, with the quiet zone scanners need.
fn qr(code: &[Vec<bool>]) -> Div {
    const MODULE: f32 = 4.;
    let mut grid = div()
        .flex()
        .flex_none()
        .flex_col()
        .p(px(MODULE * 4.))
        .rounded(px(6.))
        .bg(gpui_kit::white())
        .debug_selector(|| "pair-qr".into());
    for line in code {
        let mut row = div().flex();
        for dark in line {
            row = row.child(
                div()
                    .size(px(MODULE))
                    .when(*dark, |d| d.bg(gpui_kit::black())),
            );
        }
        grid = grid.child(row);
    }
    grid
}

/// A pairing link as shown: up to the first characters of the host's id. Copy takes it whole,
/// with the relay and its login, which stay off the screen.
fn short_link(link: &str) -> String {
    match link.find("&host=") {
        Some(at) => {
            let id: String = link[at + 6..].chars().take_while(|c| *c != '&').collect();
            match id.char_indices().nth(8) {
                Some((cut, _)) => format!("{}{}…", &link[..at + 6], &id[..cut]),
                None => format!("{}{id}", &link[..at + 6]),
            }
        }
        None => link.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        let now = 1_700_000_000_000;
        let min = 60_000;
        assert_eq!(ago(now - 5_000, now), "just now");
        assert_eq!(ago(now + min, now), "just now");
        assert_eq!(ago(now - 5 * min, now), "5 min ago");
        assert_eq!(ago(now - 61 * min, now), "1 hour ago");
        assert_eq!(ago(now - 49 * 60 * min, now), "2 days ago");
    }

    #[test]
    fn loopback_addresses() {
        assert!(loopback("127.0.0.1:7391") && loopback("[::1]:7391"));
        assert_eq!(
            short_link("https://recur.build/pair/#pair=AB-CD&host=0123456789abcdef&token=t"),
            "https://recur.build/pair/#pair=AB-CD&host=01234567…"
        );
        assert_eq!(short_link("ws://h/#pair=AB"), "ws://h/#pair=AB");
        assert!(!loopback("100.64.0.1:7391") && !loopback("mini"));
    }
}
