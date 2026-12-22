//! Sandboxes: the places they run (Docker, Vercel, …), each with its profiles, and how much they
//! may run.

use std::time::Duration;

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use recur_services::api::{
    DockerContext, GLOBAL_TERMINALS, SandboxCheck, SandboxKind, SandboxLimits, SandboxLive,
    SandboxNetwork, SandboxPrepared, SandboxProfile, SandboxProvider, SandboxSettings,
    SandboxSetup,
};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::provider_icon;
use recur_ui::style::button_label;
use recur_ui::text::{Text, TextStyled, span, text};
use recur_ui::widgets::{ToastKind, settings_group, settings_groups};
use recur_view_core::sandboxes::span_words;
use recur_view_core::toast;

use super::machines::ROWS;
use super::modal::{Form, Parts, body, cancel_button, foot, go_button, labeled};
use crate::field::FieldOpts;
use crate::nav::Section;
use crate::style::{
    Head, InpStyle, Row, code, copy, ctrl, danger_btn, desc, field_msg, hsla, inp, lead, mm_radio,
    note, rows, seg, seg_btn, status_head, status_table, tbtn_label, tog, tokens,
};
use crate::view::SettingsView;

const WATCH: Duration = Duration::from_secs(2);

/// A kind of place sandboxes run, as Add offers it: one entry each. Its form is, in order: where
/// it runs (`at`, offered when not empty), the check of that place, which the Manager makes with
/// the driver (`probe_sandbox_provider`) and which has to pass before Connect, its fields, and a
/// name. A new vendor is a driver (`recur_runners`), a `SandboxKind`, its `ShippedDrivers` arm in
/// `crates/remote` and an entry here.
pub(crate) struct Vendor {
    pub kind: SandboxKind,
    /// Its mark (`provider_icon`).
    pub id: &'static str,
    pub name: &'static str,
    /// What it is and what it costs, in a line.
    pub about: &'static str,
    /// Where it may run, the first by default; empty for a service.
    pub at: &'static [At],
    pub fields: &'static [VendorField],
    /// The button that tries it on a person's own account, which costs this.
    pub trial: Option<&'static str>,
}

/// A field of a vendor's form, and where it is kept.
pub(crate) struct VendorField {
    pub into: Into,
    pub label: &'static str,
    pub hint: &'static str,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Into {
    /// The key, written to the credential store and never read back.
    Key,
    Team,
    Project,
    /// A self-hosted server, behind "Use a self-hosted server".
    Server,
}

pub(crate) const VENDORS: &[Vendor] = &[
    Vendor {
        kind: SandboxKind::Docker,
        id: "docker",
        name: "Docker",
        about: "Containers on a Docker engine on this Mac or a server you own. Free.",
        at: &[At::Here, At::Server, At::Context],
        fields: &[],
        trial: None,
    },
    Vendor {
        kind: SandboxKind::Vercel,
        id: "vercel",
        name: "Vercel",
        about: "Vercel Sandbox on your account. Vercel bills CPU and memory while a sandbox runs.",
        at: &[],
        fields: &[
            VendorField {
                into: Into::Key,
                label: "Access token",
                hint: "from vercel.com/account/tokens",
            },
            VendorField {
                into: Into::Team,
                label: "Team id",
                hint: "team_…",
            },
            VendorField {
                into: Into::Project,
                label: "Project id",
                hint: "prj_…",
            },
        ],
        trial: Some("Run a test (up to $0.02)"),
    },
    Vendor {
        kind: SandboxKind::Sprites,
        id: "sprites",
        name: "Sprites",
        about: "Linux VMs on Fly.io that pause when idle. Fly.io bills CPU and memory in use, plus disk.",
        at: &[],
        fields: &[VendorField {
            into: Into::Key,
            label: "API token",
            hint: "from sprites.dev/account",
        }],
        trial: Some("Run a test (up to $0.03)"),
    },
    Vendor {
        kind: SandboxKind::E2b,
        id: "e2b",
        name: "E2B",
        about: "Firecracker VMs on E2B that pause with memory and disk intact. E2B bills CPU and memory while a sandbox runs.",
        at: &[],
        fields: &[
            VendorField {
                into: Into::Key,
                label: "API key",
                hint: "e2b_… from e2b.dev/dashboard",
            },
            VendorField {
                into: Into::Server,
                label: "Server",
                hint: "e2b.example.com (blank for E2B cloud)",
            },
        ],
        trial: Some("Run a test (up to $0.02)"),
    },
    Vendor {
        kind: SandboxKind::Instabox,
        id: "instabox",
        name: "InstaBox",
        about: "Firecracker VMs on InstaBox that pause with memory and disk intact. One is free; paid plans bill CPU and memory while a sandbox runs.",
        at: &[],
        fields: &[VendorField {
            into: Into::Key,
            label: "API key",
            hint: "ibk_… from dashboard.instabox.sh/api-keys",
        }],
        trial: None,
    },
    Vendor {
        kind: SandboxKind::Incus,
        id: "incus",
        name: "Incus",
        about: "System containers, or VMs if KVM is available, on a Linux server you own. Recur can install Incus. Free.",
        at: &[At::Server],
        fields: &[],
        trial: None,
    },
    Vendor {
        kind: SandboxKind::Apple,
        id: "apple",
        name: "Apple container",
        about: "A lightweight VM per sandbox, on this Mac or another Mac over ssh. Needs Apple silicon and macOS 26. Free. The network rule is enforced inside each sandbox, which is weaker than Docker's.",
        at: &[At::Here, At::Server],
        fields: &[],
        trial: None,
    },
    Vendor {
        kind: SandboxKind::Firecrab,
        id: "firecrab",
        name: "Firecracker (Firecrab)",
        about: "A Firecracker microVM per sandbox via Firecrab, on a Linux server with KVM or a Mac with M3 or later (inside Firecrab's VM). Recur can install Firecrab. Free.",
        at: &[At::Here, At::Server],
        fields: &[],
        trial: None,
    },
];

fn vendor(kind: SandboxKind) -> &'static Vendor {
    VENDORS
        .iter()
        .find(|v| v.kind == kind)
        .unwrap_or(&VENDORS[0])
}

/// The field of a vendor's form.
fn field_key(into: Into) -> &'static str {
    match into {
        Into::Key => "sbx-p-key",
        Into::Team => "sbx-p-team",
        Into::Project => "sbx-p-project",
        Into::Server => "sbx-p-server",
    }
}

/// Where a vendor's sandboxes run, for one that runs on a machine of the person's.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum At {
    /// The Manager's own machine: this Mac, or the Manager's.
    #[default]
    Here,
    /// A machine reached by the Manager's ssh (`SandboxProvider::ssh`).
    Server,
    /// A Docker context of the Manager's user (`SandboxProvider::context`).
    Context,
}

const HERE: &str = if cfg!(target_os = "macos") {
    "this Mac"
} else {
    "this computer"
};

#[derive(Default)]
pub(crate) struct SandboxesPane {
    set: Option<SandboxSettings>,
    /// The vendors to add one of show.
    adding: bool,
    /// The provider or profile whose form shows; an empty id is a new one.
    provider: Option<SandboxProvider>,
    profile: Option<SandboxProfile>,
    /// Where the open form's sandboxes run, and what was found there by its target: none yet
    /// while it is looked at.
    at: At,
    probe: Option<(String, Option<SandboxCheck>)>,
    contexts: Vec<DockerContext>,
    /// Incus: what setting it up at the open form's server would do, by target, while it is
    /// looked at; and whether a terminal runs it now.
    setup: Option<(String, Option<Result<SandboxSetup, String>>)>,
    setting_up: bool,
    /// The open profile's size is its own, not one of [`SIZES`].
    custom_size: bool,
    /// The open provider form shows its server field.
    self_hosted: bool,
    error: String,
    saving: bool,
    checking: String,
    removing: String,
}

/// The sizes a profile is offered, by name: CPUs and memory in MB.
const SIZES: [(&str, i64, i64); 3] = [("Small", 2, 4096), ("Medium", 4, 8192), ("Large", 8, 16384)];

fn size_of(p: &SandboxProfile) -> Option<&'static str> {
    let named = SIZES
        .iter()
        .find(|(_, c, m)| (*c, *m) == (p.cpus, p.memory_mb));
    named.map(|(n, ..)| *n)
}

fn minutes(n: i64) -> String {
    span_words(n * 60_000)
}

/// "Small: 2 CPU, 4 GB · stops 1 h after Recur closes · default network · no approvals".
fn profile_line(p: &SandboxProfile) -> String {
    let gb = p.memory_mb as f64 / 1024.;
    let size = match size_of(p) {
        Some(name) => format!("{name}: {} CPU, {gb} GB", p.cpus),
        None => format!("{} CPU, {gb} GB", p.cpus),
    };
    let network = match p.network {
        SandboxNetwork::Default => "default network",
        SandboxNetwork::Only => "allowlisted domains",
        SandboxNetwork::Open => "open network",
    };
    let asks = match p.ask {
        true => "approvals required",
        false => "no approvals",
    };
    format!(
        "{size} · stops {} after Recur closes · {network} · {asks}",
        minutes(p.run_min)
    )
}

/// The host of `[user@]host[:port]`.
fn host(ssh: &str) -> &str {
    let h = ssh.rsplit('@').next().unwrap_or(ssh);
    match h.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => h,
    }
}

/// Where a provider is, in plain words; `here` is the Manager's machine.
fn place_words(p: &SandboxProvider, here: &str) -> String {
    let v = vendor(p.kind);
    match p.kind {
        SandboxKind::Docker if !p.ssh.is_empty() => format!("Docker on {} over ssh", host(&p.ssh)),
        SandboxKind::Docker if !p.context.is_empty() => format!("Docker context {}", p.context),
        SandboxKind::Docker => format!("Docker on {here}"),
        SandboxKind::Incus => format!("Incus on {} over ssh", host(&p.ssh)),
        SandboxKind::Apple if !p.ssh.is_empty() => {
            format!("Apple container on {} over ssh", host(&p.ssh))
        }
        SandboxKind::Apple => format!("Apple container on {here}"),
        SandboxKind::Firecrab if !p.ssh.is_empty() => {
            format!("Firecrab on {} over ssh", host(&p.ssh))
        }
        SandboxKind::Firecrab => format!("Firecrab on {here}"),
        SandboxKind::E2b if !p.server.is_empty() => format!("E2B at {}", p.server),
        _ => {
            let at: Vec<&str> = [&p.team, &p.project]
                .into_iter()
                .filter(|s| !s.is_empty())
                .map(String::as_str)
                .collect();
            match at.is_empty() {
                true => v.name.to_owned(),
                false => format!("{} · {}", v.name, at.join(" / ")),
            }
        }
    }
}

/// A name for a new one, until the person gives another.
fn suggested(p: &SandboxProvider, here: &str) -> String {
    match p.kind {
        SandboxKind::Docker if !p.ssh.is_empty() => format!("Docker on {}", host(&p.ssh)),
        SandboxKind::Docker if !p.context.is_empty() => format!("Docker on {}", p.context),
        SandboxKind::Docker => format!("Docker on {here}"),
        SandboxKind::Incus if !p.ssh.is_empty() => format!("Incus on {}", host(&p.ssh)),
        SandboxKind::Apple if !p.ssh.is_empty() => format!("Apple container on {}", host(&p.ssh)),
        SandboxKind::Apple => format!("Apple container on {here}"),
        SandboxKind::Firecrab if !p.ssh.is_empty() => format!("Firecrab on {}", host(&p.ssh)),
        SandboxKind::Firecrab => format!("Firecrab on {here}"),
        SandboxKind::E2b if !p.server.is_empty() => format!("E2B at {}", p.server),
        k => vendor(k).name.to_owned(),
    }
}

/// "this Mac" to begin a sentence with.
fn upper(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// What a probe is of.
fn target(p: &SandboxProvider) -> String {
    format!("{}|{}", p.ssh, p.context)
}

/// Kinds that Recur sets up where they run, after a person agreed to the commands.
fn set_up_by_recur(kind: SandboxKind) -> bool {
    matches!(kind, SandboxKind::Incus | SandboxKind::Firecrab)
}

/// What setting `p`'s kind up where it runs would do.
async fn plan(
    manager: &std::sync::Arc<dyn recur_services::api::ManagerService>,
    p: &SandboxProvider,
) -> recur_services::Result<SandboxSetup> {
    match p.kind {
        SandboxKind::Firecrab => manager.plan_firecrab(&p.ssh).await,
        _ => manager.plan_incus(&p.ssh).await,
    }
}

/// A context of another engine than one of this machine's.
fn elsewhere(c: &DockerContext) -> bool {
    !c.endpoint.starts_with("unix://") && !c.endpoint.starts_with("npipe://")
}

impl SettingsView {
    /// Follows the sandbox settings while the page shows.
    pub(crate) fn watch_sandboxes(&mut self, g: u64, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let set = manager.sandbox_settings().await.ok();
                let live = this.update(cx, |this, cx| {
                    if !this.fx.live("section", g) {
                        return false;
                    }
                    if this.sandboxes.set != set {
                        this.sandboxes.set = set;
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

    fn refresh_sandboxes(&mut self, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let set = manager.sandbox_settings().await.ok();
            let _ = this.update(cx, |this, cx| {
                this.sandboxes.set = set;
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs a call of the Manager, says its error in the form, and reads all of it again.
    fn sandbox_call<T: 'static>(
        &mut self,
        call: impl Future<Output = recur_services::Result<T>> + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.sandboxes.error.clear();
        self.sandboxes.saving = true;
        cx.spawn(async move |this, cx| {
            let r = call.await;
            let _ = this.update(cx, |this, cx| {
                this.sandboxes.saving = false;
                match r {
                    Ok(v) => done(this, v, cx),
                    Err(e) => this.sandboxes.error = e.message,
                }
                this.refresh_sandboxes(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn drop_fields(&mut self, prefix: &str) {
        self.fields.retain(|k, _| !k.starts_with(prefix));
    }

    /// The Manager, when it is another machine.
    fn manager_name(&self, cx: &gpui_kit::App) -> Option<String> {
        let machines = &self.vcx.state.read(cx).machines;
        machines.iter().find(|m| m.manager).map(|m| m.name.clone())
    }

    /// What its own engine's machine is called.
    fn here(&self, cx: &gpui_kit::App) -> String {
        self.manager_name(cx).unwrap_or_else(|| HERE.to_owned())
    }

    pub(crate) fn sandboxes_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(set) = self.sandboxes.set.clone() else {
            return div()
                .debug_selector(|| "sandboxes-none".into())
                .child(
                    note(false, cx).child(
                        text("The Manager is not connected.")
                            .size(12.)
                            .color(tokens(cx).muted),
                    ),
                )
                .into_any_element();
        };
        settings_groups()
            .children(self.places_group(&set, window, cx))
            .when(!set.providers.is_empty(), |d| {
                d.child(self.profiles_group(&set, window, cx))
            })
            .children(self.start_ready_group(&set, window, cx))
            .when(!set.providers.is_empty(), |d| {
                d.child(self.sandbox_limits_group(&set, window, cx))
            })
            .children(self.orphans_group(&set, window, cx))
            .into_any_element()
    }

    // ---- where they run ----

    /// A card a provider, as Agents has one an agent, and the way to another; the vendors to
    /// choose from while there is none.
    fn places_group(
        &mut self,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        const ABOUT: &str = "A sandbox is an isolated machine for one workspace. Agents keep working there while Recur is closed, and it sleeps when they finish. Choose a provider under Runs on in New workspace.";
        if set.providers.is_empty() {
            let list = self.vendor_rows(cx);
            return vec![
                settings_group("grp-sandbox-places", "Providers")
                    .blurb(ABOUT)
                    .child(rows(ROWS, list, window, cx))
                    .into_any_element(),
            ];
        }
        let mut out = vec![lead("sandbox-lead", vec![span(ABOUT)], cx).into_any_element()];
        for p in &set.providers {
            out.push(self.provider_card(p, set, window, cx));
        }
        out.push(
            div()
                .flex()
                .child(
                    tbtn_label("sandbox-add", "Add provider…", false, cx)
                        .debug_selector(|| "btn:sandbox-add".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| this.add_sandbox_place(cx))),
                )
                .into_any_element(),
        );
        out
    }

    /// Turns a provider on or off: New workspace offers it only while it is on.
    fn set_provider_on(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        let set = self.sandboxes.set.as_ref();
        let Some(mut p) = set.and_then(|s| s.providers.iter().find(|p| p.id == id).cloned()) else {
            return;
        };
        p.off = !on;
        if let Some(set) = &mut self.sandboxes.set
            && let Some(x) = set.providers.iter_mut().find(|x| x.id == id)
        {
            x.off = !on;
        }
        let manager = self.vcx.services.manager.clone();
        self.sandbox_call(
            async move { manager.save_sandbox_provider(&p, "").await },
            |_, _, _| {},
            cx,
        );
    }

    /// One row a vendor, to add one of.
    fn vendor_rows(&mut self, cx: &mut Context<Self>) -> Vec<Row> {
        let here = self.here(cx);
        VENDORS
            .iter()
            .map(|v| {
                let kind = v.kind;
                let sel = format!("btn:sandbox-add-{}", v.id);
                Row::new()
                    .id(SharedString::from(format!("sandbox-vendor:{}", v.name)))
                    .child(with_mark(
                        v.id,
                        copy(
                            &format!("sandbox-vendor:{}", v.id),
                            v.name,
                            Some(vec![span(v.about.replace("this Mac", &here))]),
                            cx,
                        ),
                        cx,
                    ))
                    .child(
                        ctrl().child(
                            tbtn_label(
                                SharedString::from(format!("sandbox-add-{}", v.id)),
                                "Choose",
                                false,
                                cx,
                            )
                            .debug_selector(move || sel.clone())
                            .on_click(cx.guarded_listener(
                                move |this, _, _, cx| {
                                    this.open_provider(
                                        SandboxProvider {
                                            kind,
                                            ..SandboxProvider::default()
                                        },
                                        cx,
                                    )
                                },
                            )),
                        ),
                    )
            })
            .collect()
    }

    /// Shows the vendors to add one of (drivers and specs).
    pub fn add_sandbox_place(&mut self, cx: &mut Context<Self>) {
        self.close_provider(cx);
        self.sandboxes.adding = true;
        self.open_form(Form::Place, cx);
    }

    /// The modal's provider: the vendors to add one of, or a provider's form.
    pub(super) fn place_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        if let Some(p) = self.sandboxes.provider.clone() {
            return self.provider_parts(&p, window, cx);
        }
        let list = self.vendor_rows(cx);
        Parts {
            title: "Add a sandbox provider".to_owned(),
            body: body().pb(px(8.)).child(rows(ROWS, list, window, cx)),
            foot: None,
        }
    }

    /// Asks before a provider is removed, saying what goes with it (drivers and specs).
    pub fn ask_remove_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        id.clone_into(&mut self.sandboxes.removing);
        cx.notify();
    }

    /// Opens a provider's form (drivers and specs): where it runs is looked at at once.
    pub fn open_provider(&mut self, p: SandboxProvider, cx: &mut Context<Self>) {
        self.drop_fields("sbx-p-");
        self.sandboxes.error.clear();
        self.sandboxes.self_hosted = !p.server.is_empty();
        self.sandboxes.profile = None;
        self.sandboxes.probe = None;
        self.sandboxes.at = match () {
            _ if !p.ssh.is_empty() => At::Server,
            _ if !p.context.is_empty() => At::Context,
            _ => vendor(p.kind).at.first().copied().unwrap_or_default(),
        };
        if !vendor(p.kind).at.is_empty() {
            self.probe_engine(p.clone(), cx);
            let manager = self.vcx.services.manager.clone();
            cx.spawn(async move |this, cx| {
                let contexts = manager.docker_contexts().await.unwrap_or_default();
                let _ = this.update(cx, |this, cx| {
                    this.sandboxes.contexts = contexts;
                    cx.notify();
                });
            })
            .detach();
        }
        self.sandboxes.provider = Some(p);
        self.open_form(Form::Place, cx);
        cx.notify();
    }

    pub(super) fn close_provider(&mut self, cx: &mut Context<Self>) {
        self.sandboxes.provider = None;
        self.sandboxes.adding = false;
        self.sandboxes.probe = None;
        self.sandboxes.setup = None;
        self.sandboxes.error.clear();
        self.drop_fields("sbx-p-");
        cx.notify();
    }

    /// Asks the Manager whether `p` works where it says, and keeps what it found.
    fn probe_engine(&mut self, p: SandboxProvider, cx: &mut Context<Self>) {
        if vendor(p.kind).at.is_empty() {
            return;
        }
        let t = target(&p);
        self.sandboxes.probe = Some((t.clone(), None));
        if set_up_by_recur(p.kind) {
            self.plan_setup(&p, cx);
        }
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let found = match manager.probe_sandbox_provider(&p).await {
                Ok(c) => c,
                Err(e) => SandboxCheck {
                    error: e.message,
                    ..SandboxCheck::default()
                },
            };
            let _ = this.update(cx, |this, cx| {
                if let Some((at, found_now)) = &mut this.sandboxes.probe
                    && *at == t
                {
                    if found.no_vms
                        && let Some(p) = &mut this.sandboxes.provider
                    {
                        p.vm = false;
                    }
                    *found_now = Some(found);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Changes where the open form's sandboxes run, and looks there.
    fn engine_at(&mut self, engine: At, ssh: &str, context: &str, cx: &mut Context<Self>) {
        self.sandboxes.at = engine;
        let Some(p) = &mut self.sandboxes.provider else {
            return;
        };
        (p.ssh, p.context) = (ssh.trim().to_owned(), context.to_owned());
        let p = p.clone();
        match engine {
            At::Server if p.ssh.is_empty() => {
                self.sandboxes.probe = None;
                self.sandboxes.setup = None;
            }
            At::Context if p.context.is_empty() => self.sandboxes.probe = None,
            _ => self.probe_engine(p, cx),
        }
        cx.notify();
    }

    fn provider_card(
        &mut self,
        p: &SandboxProvider,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = tokens(cx);
        let v = vendor(p.kind);
        let check = set.checks.get(&p.id);
        let checking = self.sandboxes.checking == p.id;
        let head = match check {
            _ if checking => status_head(Head::Muted, "Checking…", cx),
            None => status_head(Head::Muted, "Not checked yet", cx),
            Some(c) if c.error.is_empty() => status_head(Head::Ok, "Works", cx),
            Some(_) => status_head(Head::Bad, "Not working", cx),
        };
        let place = place_words(p, &self.here(cx));
        let mut items = match place == p.name {
            true => Vec::new(),
            false => vec![("Where", place, false)],
        };
        if let Some(c) = check.filter(|c| c.error.is_empty()) {
            let found = match v.at.is_empty() {
                true => "Account",
                false => "Found",
            };
            if !c.name.is_empty() {
                items.push((found, c.name.clone(), true));
            }
            let running = match c.running {
                0 => "None".to_owned(),
                n => n.to_string(),
            };
            items.push(("Running", running, false));
            if !c.prices.is_empty() {
                let prices = c
                    .prices
                    .iter()
                    .map(|x| format!("{} ${} per {}", x.what, x.usd, x.per));
                items.push(("Prices", prices.collect::<Vec<_>>().join(", "), true));
            }
            let alone = match c.stops_when_done {
                true => "Stops when the agent finishes",
                false => "Runs until its max run time",
            };
            items.push(("With Recur closed", alone.to_owned(), false));
            if p.kind == SandboxKind::Apple {
                let rule = "Enforced inside the sandbox; root there could bypass it";
                items.push(("Network rule", rule.to_owned(), true));
            }
        }
        let removing = self.sandboxes.removing == p.id;
        let (id, edit) = (p.id.clone(), p.clone());
        let controls = if removing {
            let yes = p.id.clone();
            ctrl()
                .gap(px(8.))
                .child(
                    danger_btn("sandbox-remove-yes", true, false, cx)
                        .debug_selector(|| "btn:sandbox-remove-yes".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.sandboxes.removing.clear();
                            let manager = this.vcx.services.manager.clone();
                            let id = yes.clone();
                            this.sandbox_call(
                                async move { manager.delete_sandbox_provider(&id).await },
                                |_, (), _| {},
                                cx,
                            );
                        }))
                        .child(button_label("Remove", 12., weight::MEDIUM)),
                )
                .child(
                    tbtn_label("sandbox-remove-no", "Cancel", false, cx).on_click(
                        cx.guarded_listener(|this, _, _, cx| {
                            this.sandboxes.removing.clear();
                            cx.notify();
                        }),
                    ),
                )
        } else {
            let (remove, name) = (p.id.clone(), p.name.clone());
            let trial = v.trial.map(|label| {
                let (id, running) = (p.id.clone(), set.live.get(&p.id).is_some_and(|l| l.running));
                tbtn_label(
                    "sandbox-try",
                    if running { "Trying…" } else { label },
                    running,
                    cx,
                )
                .debug_selector(|| "btn:sandbox-try".into())
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    let (manager, id) = (this.vcx.services.manager.clone(), id.clone());
                    this.sandbox_call(
                        async move { manager.try_sandbox_provider(&id).await },
                        |_, (), _| {},
                        cx,
                    );
                }))
            });
            ctrl()
                .gap(px(8.))
                .children(trial)
                .child(
                    tbtn_label(
                        SharedString::from(format!("sandbox-check:{id}")),
                        "Check",
                        checking,
                        cx,
                    )
                    .debug_selector(|| "btn:sandbox-check".into())
                    .on_click(
                        cx.guarded_listener(move |this, _, _, cx| this.check_sandboxes(&id, cx)),
                    ),
                )
                .child(
                    tbtn_label(
                        SharedString::from(format!("sandbox-edit:{}", p.id)),
                        "Edit",
                        false,
                        cx,
                    )
                    .debug_selector(|| "btn:sandbox-edit-provider".into())
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        this.open_provider(edit.clone(), cx)
                    })),
                )
                .child(
                    tbtn_label(
                        SharedString::from(format!("sandbox-remove:{}", p.id)),
                        "Remove…",
                        false,
                        cx,
                    )
                    .debug_selector(move || format!("btn:sandbox-remove:{name}"))
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        this.ask_remove_provider(&remove, cx)
                    })),
                )
        };
        let mut body = div().flex().flex_col().gap(px(10.)).w_full().child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(with_mark(v.id, head, cx))
                .child(controls),
        );
        if removing {
            let said = "Remove this provider? Profiles are kept.".to_owned();
            let sel = format!("sandbox-remove-says={said}");
            body = body.child(
                div()
                    .debug_selector(move || sel.clone())
                    .child(text(said).size(12.5).leading(1.4).color(t.coral)),
            );
        }
        if !items.is_empty() {
            body = body.child(status_table(&format!("sandbox-at:{}", p.id), items, cx));
        }
        if let Some(c) = check.filter(|c| !c.error.is_empty()) {
            body = body.child(failure(&c.error, cx));
        }
        if let Some(l) = set.live.get(&p.id) {
            body = body.child(live_check(l, cx));
        }
        let row = Row::stack()
            .id(SharedString::from(format!("sandbox-provider:{}", p.name)))
            .child(body);
        let (me, id) = (cx.entity().downgrade(), p.id.clone());
        settings_group(
            SharedString::from(format!("grp-sandbox:{}", p.id)),
            p.name.clone(),
        )
        .override_toggle(
            !p.off,
            false,
            Some(format!("Use {}", p.name).into()),
            move |on, _, cx| {
                let _ = me.update(cx, |this, cx| this.set_provider_on(&id, on, cx));
            },
        )
        .child(rows(ROWS, vec![row], window, cx))
        .into_any_element()
    }

    /// What a sandbox is like, on any provider: one row each, and the way to another.
    fn profiles_group(
        &mut self,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = Vec::new();
        for x in &set.profiles {
            let edit = x.clone();
            let sel = format!("btn:sandbox-edit-profile:{}", x.name);
            list.push(
                Row::new()
                    .id(SharedString::from(format!("sandbox-profile:{}", x.name)))
                    .child(copy(
                        &format!("sandbox-profile:{}", x.id),
                        x.name.clone(),
                        Some(vec![span(profile_line(x))]),
                        cx,
                    ))
                    .child(
                        ctrl().child(
                            tbtn_label(
                                SharedString::from(format!("sandbox-profile-edit:{}", x.id)),
                                "Edit",
                                false,
                                cx,
                            )
                            .debug_selector(move || sel.clone())
                            .aria_label(format!("Edit {}", x.name))
                            .on_click(cx.guarded_listener(
                                move |this, _, _, cx| this.open_profile(edit.clone(), cx),
                            )),
                        ),
                    ),
            );
        }
        let first = set.profiles.is_empty();
        list.push(
            Row::new()
                .id("sandbox-new-profile")
                .child(copy(
                    "sandbox-new-profile",
                    "Add a profile",
                    Some(vec![span(match first {
                        true => "Providers show up in New workspace once a profile exists.",
                        false => "For example, a larger size or a different network rule.",
                    })]),
                    cx,
                ))
                .child(
                    ctrl().child(
                        tbtn_label("sandbox-new-profile", "Add profile…", false, cx)
                            .debug_selector(|| "btn:sandbox-new-profile".into())
                            .on_click(cx.guarded_listener(|this, _, _, cx| {
                                this.open_profile(SandboxProfile::default(), cx)
                            })),
                    ),
                ),
        );
        settings_group("grp-sandbox-profiles", "Profiles")
            .blurb("Size, run time and network access for sandboxes. Every provider can use every profile.")
            .child(rows(ROWS, list, window, cx))
            .into_any_element()
    }

    /// The projects that start ready, at the provider that keeps their snapshot.
    fn start_ready_group(
        &mut self,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if set.prepared.is_empty() {
            return None;
        }
        let names: Vec<(String, String)> = {
            let s = self.vcx.state.read(cx);
            s.projects
                .iter()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect()
        };
        let mut list = Vec::new();
        for x in &set.prepared {
            let project = names.iter().find(|(id, _)| *id == x.project_id);
            let project = project.map_or(x.project_id.as_str(), |(_, n)| n.as_str());
            let at = set.providers.iter().find(|p| p.id == x.provider);
            let at = at.map_or("a removed provider", |p| p.name.as_str());
            list.push(
                Row::new()
                    .id(SharedString::from(format!("sandbox-ready:{project}:{at}")))
                    .child(copy(
                        &format!("sandbox-ready:{}:{}", x.provider, x.project_id),
                        format!("{project} on {at}"),
                        Some(vec![span(x.line(super::machines::now_ms()))]),
                        cx,
                    ))
                    .child(self.ready_controls(x, cx)),
            );
        }
        Some(
            settings_group("grp-sandbox-ready", "Start ready")
                .blurb("A snapshot at the provider with the project's code cloned and setup script run, so new sandboxes start ready. Rebuilt when the base branch moves; the provider may charge for storage. Turn it on in a project's settings.")
                .child(rows(ROWS, list, window, cx))
                .into_any_element(),
        )
    }

    /// Rebuild, and turn off.
    pub(crate) fn ready_controls(&mut self, x: &SandboxPrepared, cx: &mut Context<Self>) -> Div {
        let busy = !x.now.is_empty();
        let (again, gone) = (
            (x.provider.clone(), x.project_id.clone()),
            (x.provider.clone(), x.project_id.clone()),
        );
        let id = format!("{}:{}", x.provider, x.project_id);
        ctrl()
            .gap(px(8.))
            .child(
                tbtn_label(
                    SharedString::from(format!("sbx-ready-again:{id}")),
                    "Rebuild",
                    busy,
                    cx,
                )
                .debug_selector(|| "btn:sandbox-ready-again".into())
                .when(!busy, |d| {
                    d.on_click(cx.guarded_listener(move |this, _, _, cx| {
                        let (provider, project) = again.clone();
                        this.start_ready(&provider, &project, true, cx)
                    }))
                }),
            )
            .child(
                tbtn_label(
                    SharedString::from(format!("sbx-ready-off:{id}")),
                    "Turn off",
                    false,
                    cx,
                )
                .debug_selector(|| "btn:sandbox-ready-off".into())
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    let (provider, project) = gone.clone();
                    this.start_ready(&provider, &project, false, cx)
                })),
            )
    }

    /// Has a project start ready at a provider, or not.
    pub(crate) fn start_ready(
        &mut self,
        provider: &str,
        project: &str,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let manager = self.vcx.services.manager.clone();
        let (provider, project) = (provider.to_owned(), project.to_owned());
        self.sandbox_call(
            async move {
                match on {
                    true => manager.prepare_sandbox(&provider, &project).await,
                    false => manager.delete_prepared_sandbox(&provider, &project).await,
                }
            },
            |_, (), _| {},
            cx,
        );
    }

    /// Asks a provider who the key is (drivers and specs).
    pub fn check_sandboxes(&mut self, id: &str, cx: &mut Context<Self>) {
        id.clone_into(&mut self.sandboxes.checking);
        let (manager, id) = (self.vcx.services.manager.clone(), id.to_owned());
        cx.spawn(async move |this, cx| {
            let checked = manager.check_sandbox_provider(&id).await;
            let _ = this.update(cx, |this, cx| {
                this.sandboxes.checking.clear();
                if let Err(e) = checked {
                    toast(ToastKind::Error, e.message, cx);
                }
                this.refresh_sandboxes(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// A field that starts out holding `value`; a key's is masked, a number's right-aligned.
    fn form_input(
        &mut self,
        key: &str,
        value: &str,
        hint: &str,
        num: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let opts = FieldOpts {
            masked: key.contains("-key"),
            align_right: num,
        };
        let fresh = !self.fields.contains_key(key);
        let mut input = self.field(key, opts, window, cx);
        if fresh && !value.is_empty() {
            self.field_rewrite(key, value.to_owned());
            input = self.field(key, opts, window, cx);
        }
        let style = match num {
            true => InpStyle::NUM,
            false => InpStyle::BASE,
        };
        inp(
            &input,
            &SharedString::from(hint.to_owned()),
            style,
            window,
            cx,
        )
    }

    /// A field with its label; a key's is masked.
    fn labeled(
        &mut self,
        key: &str,
        label: &str,
        value: &str,
        hint: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let input = self.form_input(key, value, hint, false, window, cx);
        labeled(label.to_owned(), format!("inp:{label}"), input, cx)
            .flex_1()
            .min_w(px(220.))
    }

    /// A settings row with a text field at its end.
    fn text_row(
        &mut self,
        key: &str,
        label: &str,
        value: &str,
        hint: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Row {
        let input = self.form_input(key, value, hint, false, window, cx);
        let sel = format!("inp:{label}");
        Row::new()
            .child(copy(key, label.to_owned(), None, cx))
            .child(
                ctrl().w(px(260.)).child(
                    div()
                        .flex()
                        .w_full()
                        .debug_selector(move || sel.clone())
                        .child(input),
                ),
            )
    }

    /// A settings row with a number field at its end, and its unit after it.
    #[allow(clippy::too_many_arguments)]
    fn num_row(
        &mut self,
        key: &str,
        label: &str,
        about: Option<String>,
        value: &str,
        unit: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Row {
        let input = self.form_input(key, value, "", true, window, cx);
        let sel = format!("inp:{label}");
        let about = about.map(|a| vec![span(a)]);
        Row::new()
            .child(copy(key, label.to_owned(), about, cx))
            .child(
                ctrl()
                    .gap(px(8.))
                    .child(div().debug_selector(move || sel.clone()).child(input))
                    .child(
                        div()
                            .w(px(22.))
                            .child(text(unit).size(12.).color(tokens(cx).muted)),
                    ),
            )
    }

    /// A provider's form, in the modal.
    fn provider_parts(
        &mut self,
        p: &SandboxProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Parts {
        let t = tokens(cx);
        let v = vendor(p.kind);
        let new = p.id.is_empty();
        let here = self.here(cx);
        let title = match new {
            true => format!("Add {}", v.name),
            false => format!("Edit {}", p.name),
        };
        let head = desc(
            SharedString::from(format!("sandbox-provider-form:{}", p.id)),
            vec![span(v.about.replace("this Mac", &here))],
            cx,
        );
        let mut form = div().flex().flex_col().gap(px(14.));
        if !v.at.is_empty() {
            form = form.child(self.at_part(p, window, cx));
        }
        let mut fields = div().flex().flex_col().gap(px(12.));
        let mut hidden = false;
        for f in v.fields {
            if f.into == Into::Server && !self.sandboxes.self_hosted {
                hidden = true;
                continue;
            }
            let value = match f.into {
                Into::Key => "",
                Into::Team => p.team.as_str(),
                Into::Project => p.project.as_str(),
                Into::Server => p.server.as_str(),
            };
            let hint = match f.into {
                Into::Key if p.has_key => "stored",
                _ => f.hint,
            };
            let input = self.labeled(field_key(f.into), f.label, value, hint, window, cx);
            fields = fields.child(input);
        }
        let name = self.labeled(
            "sbx-p-name",
            "Name",
            &p.name,
            &suggested(p, &here),
            window,
            cx,
        );
        let mut fields = fields.child(name);
        if p.kind == SandboxKind::Vercel {
            let region = self.labeled("sbx-p-region", "Region", &p.region, "iad1", window, cx);
            fields = fields.child(region);
        }
        if p.kind != SandboxKind::Sprites {
            let (label, hint) = match p.kind {
                SandboxKind::E2b => ("Template", "Recur's template by default"),
                SandboxKind::Instabox => ("Template or snapshot ID", "agent-browser"),
                _ => (
                    "Image",
                    "Recur's image by default; yours needs a shell, apt and git",
                ),
            };
            fields = fields.child(self.labeled("sbx-p-image", label, &p.image, hint, window, cx));
        }
        if p.kind == SandboxKind::Incus {
            let vm = p.vm;
            let no_vms = self.probed(p).is_some_and(|c| c.no_vms);
            let about = match no_vms {
                false => vec![span(
                    "Run each sandbox as a VM with its own kernel instead of a container. Requires KVM on the server.",
                )],
                true => commands(&format!(
                    "Incus on {} can't start VMs: QEMU or /dev/kvm is missing. Install QEMU (on Debian or Ubuntu `sudo apt install qemu-system ovmf`), run `sudo systemctl restart incus`, then Check again. Cloud servers also need nested virtualization.",
                    host(&p.ssh)
                ))
                .into_iter()
                .map(|(cmd, s)| match cmd {
                    true => code(s.to_owned(), cx),
                    false => span(s.to_owned()),
                })
                .collect(),
            };
            fields = fields.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(12.))
                    .child(copy("sbx-p-vm", "Virtual machines", Some(about), cx))
                    .child(
                        tog("sbx-p-vm", "virtual machines", vm, no_vms, cx).on_click(
                            cx.guarded_listener(move |this, _, _, cx| {
                                if let Some(p) = &mut this.sandboxes.provider
                                    && !no_vms
                                {
                                    p.vm = !vm;
                                }
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }
        form = form.child(fields);
        if hidden {
            form = form.child(
                div().flex().child(
                    tbtn_label("sandbox-self-hosted", "Use a self-hosted server", false, cx)
                        .debug_selector(|| "btn:sandbox-self-hosted".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.sandboxes.self_hosted = true;
                            cx.notify();
                        })),
                ),
            );
        }

        let ready = v.at.is_empty() || !new || self.probed(p).is_some_and(|c| c.error.is_empty());
        let off = self.sandboxes.saving || !ready;
        let go = go_button(
            "sandbox-provider-save",
            if new { "Connect" } else { "Save" },
            off,
            cx,
        )
        .debug_selector(|| "btn:sandbox-provider-save".into())
        .when(!off, |d| {
            d.on_click(cx.guarded_listener(|this, _, _, cx| this.save_provider(cx)))
        });
        let back = match new && self.sandboxes.adding {
            true => tbtn_label("sandbox-provider-cancel", "Back", false, cx).on_click(
                cx.guarded_listener(|this, _, _, cx| {
                    this.close_provider(cx);
                    this.sandboxes.adding = true;
                }),
            ),
            false => tbtn_label("sandbox-provider-cancel", "Cancel", false, cx)
                .on_click(cx.guarded_listener(|this, _, window, cx| this.close_form(window, cx))),
        };
        let back = back.debug_selector(|| "btn:sandbox-provider-cancel".into());
        let _ = t;
        Parts {
            title,
            body: body()
                .gap(px(16.))
                .debug_selector(move || format!("sandbox-form:{}", v.name))
                .child(head)
                .child(form)
                .when_error(&self.sandboxes.error, cx),
            foot: Some(foot(
                vec![go.into_any_element(), back.into_any_element()],
                None,
            )),
        }
    }

    /// What the open form's engine answered, once it did.
    fn probed(&self, p: &SandboxProvider) -> Option<&SandboxCheck> {
        let (at, found) = self.sandboxes.probe.as_ref()?;
        (*at == target(p)).then_some(found.as_ref()).flatten()
    }

    /// Where a vendor's sandboxes run: this Mac, a server over ssh with the names of the ssh
    /// config, or (Docker) a context of the person's own; and what was found there.
    fn at_part(&mut self, p: &SandboxProvider, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = tokens(cx);
        let v = vendor(p.kind);
        let here = self.here(cx);
        let manager = self.manager_name(cx);
        let now = self.sandboxes.at;
        let contexts: Vec<DockerContext> = self
            .sandboxes
            .contexts
            .iter()
            .filter(|c| elsewhere(c))
            .cloned()
            .collect();
        let choices = v.at.iter().filter_map(|at| {
            Some((
                *at,
                match at {
                    At::Here => match &manager {
                        None => upper(HERE),
                        Some(m) => format!("{m} (the Manager)"),
                    },
                    At::Server if v.kind == SandboxKind::Apple => "Another Mac over ssh".to_owned(),
                    At::Server => "A server over ssh".to_owned(),
                    At::Context if contexts.is_empty() && now != At::Context => return None,
                    At::Context => "A Docker context you set up".to_owned(),
                },
            ))
        });
        let choices: Vec<_> = choices.collect();
        let one = choices.len() == 1;
        let mut radios = Vec::new();
        for (engine, label) in choices.into_iter().filter(|_| !one) {
            let sel = format!("btn:engine {label}");
            let id = format!("sbx-engine-{label}");
            radios.push((
                engine,
                mm_radio(SharedString::from(id), label, engine == now, cx)
                    .debug_selector(move || sel.clone())
                    .tab_index(0)
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        let ssh = this.field_value("sbx-p-ssh", cx);
                        match engine {
                            At::Here => this.engine_at(engine, "", "", cx),
                            At::Server => this.engine_at(engine, &ssh, "", cx),
                            At::Context => this.engine_at(engine, "", "", cx),
                        }
                    })),
            ));
        }
        let out = div().flex().flex_col().gap(px(8.)).child(
            text(format!("Where {} runs", v.name))
                .size(12.)
                .weight(weight::MEDIUM)
                .color(t.text),
        );
        // Under the choice it is about, as far in as the choice's label.
        let mut detail = div()
            .when(!one, |d| d.pl(px(33.)).pb(px(6.)))
            .flex()
            .flex_col()
            .gap(px(10.));
        match now {
            At::Here => {}
            At::Server => {
                let fresh = !self.fields.contains_key("sbx-p-ssh");
                let mut field = self.field("sbx-p-ssh", FieldOpts::default(), window, cx);
                if fresh && !p.ssh.is_empty() {
                    self.field_rewrite("sbx-p-ssh", p.ssh.clone());
                    field = self.field("sbx-p-ssh", FieldOpts::default(), window, cx);
                }
                let typed = self.field_value("sbx-p-ssh", cx).trim().to_owned();
                let whose = match &manager {
                    Some(m) => format!(
                        "{m} connects with its own ssh config and the host name it knows. Key auth only, no password prompts."
                    ),
                    None => "Uses your ssh config and agent. Key auth only, no password prompts."
                        .to_owned(),
                };
                let check = move |this: &mut Self, cx: &mut Context<Self>| {
                    let ssh = this.field_value("sbx-p-ssh", cx);
                    if !ssh.trim().is_empty() {
                        this.engine_at(At::Server, &ssh, "", cx);
                    }
                };
                detail = detail
                    .child(text(whose).size(12.).leading(1.4).color(t.muted))
                    .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(4.))
                        .child(
                            text("To run workspaces directly on the server, without containers, add it under")
                                .size(12.)
                                .color(t.muted),
                        )
                        .child(
                            div()
                                .id("sbx-to-machines")
                                .debug_selector(|| "btn:sandbox-to-machines".into())
                                .cursor_pointer()
                                .tab_index(0)
                                .child(text("Machines").size(12.).color(t.muted).underline(true))
                                .on_click(cx.guarded_listener(|this, _, window, cx| {
                                    this.close_form(window, cx);
                                    this.set_section(Section::Machines, cx)
                                })),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .gap(px(8.))
                            .capture_key_down(cx.guarded_listener(
                                move |this, e: &gpui_kit::KeyDownEvent, _, cx| {
                                    if e.keystroke.key == "enter" {
                                        check(this, cx);
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .debug_selector(|| "inp:SSH host".into())
                                    .child(inp(
                                        &field,
                                        &"user@build-box".into(),
                                        InpStyle::BASE,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(
                                tbtn_label("sbx-ssh-check", "Check", typed.is_empty(), cx)
                                    .h_auto()
                                    .debug_selector(|| "btn:sandbox-ssh-check".into())
                                    .when(!typed.is_empty(), |d| {
                                        d.on_click(cx.guarded_listener(move |this, _, _, cx| {
                                            check(this, cx)
                                        }))
                                    }),
                            ),
                    );
            }
            At::Context => {
                let mut picks = div().flex().flex_col();
                for c in contexts {
                    let on = c.name == p.context;
                    let sel = format!("btn:context {}", c.name);
                    let name = c.name.clone();
                    picks = picks.child(
                        mm_radio(
                            SharedString::from(format!("sbx-ctx-{}", c.name)),
                            format!("{} · {}", c.name, c.endpoint),
                            on,
                            cx,
                        )
                        .debug_selector(move || sel.clone())
                        .tab_index(0)
                        .on_click(cx.guarded_listener(
                            move |this, _, _, cx| this.engine_at(At::Context, "", &name, cx),
                        )),
                    );
                }
                detail = detail.child(picks);
            }
        }
        let shown = match now {
            At::Here => true,
            At::Server => !p.ssh.is_empty(),
            At::Context => !p.context.is_empty(),
        };
        if shown {
            detail = detail.child(self.probe_part(p, manager.as_deref(), &here, cx));
        }
        if one {
            return out.child(detail);
        }
        let mut list = div().flex().flex_col();
        let mut detail = Some(detail);
        for (engine, radio) in radios {
            list = list.child(radio);
            if engine == now
                && let Some(d) = detail.take()
            {
                list = list.child(d);
            }
        }
        out.child(list)
    }

    /// What the Manager found where the form points.
    fn probe_part(
        &mut self,
        p: &SandboxProvider,
        manager: Option<&str>,
        here: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = tokens(cx);
        let whose = |s: String| match manager {
            Some(m) => format!("{s} Checked from {m}."),
            None => s,
        };
        let mut out = div().flex().flex_col().gap(px(6.));
        if set_up_by_recur(p.kind)
            && let Some(step) = self.setup_part(p, manager, cx)
        {
            return out.child(step);
        }
        match self.probed(p).cloned() {
            None => {
                let on = match (&p.ssh, &p.context) {
                    (s, _) if !s.is_empty() => host(s).to_owned(),
                    (_, c) if !c.is_empty() => format!("context {c}"),
                    _ => here.to_owned(),
                };
                out = out.child(
                    div()
                        .debug_selector(|| "sandbox-probe=checking".into())
                        .child(status_head(
                            Head::Muted,
                            format!("Checking for {} on {on}…", vendor(p.kind).name),
                            cx,
                        )),
                );
            }
            Some(c) if c.error.is_empty() => {
                let sel = format!("sandbox-probe={}", c.name);
                out = out
                    .child(div().debug_selector(move || sel.clone()).child(status_head(
                        Head::Ok,
                        "Ready",
                        cx,
                    )))
                    .child(
                        div().min_w_0().child(
                            text(whose(c.name.clone()))
                                .size(12.)
                                .leading(1.4)
                                .color(t.muted),
                        ),
                    );
            }
            Some(c) => {
                let again = p.clone();
                out = out
                    .child(status_head(Head::Bad, "Not working", cx))
                    .child(failure(&c.error, cx))
                    .when_some(manager, |d, m| {
                        d.child(text(format!("Checked from {m}.")).size(12.).color(t.muted))
                    })
                    .child(
                        div().flex().child(
                            tbtn_label("sbx-probe-again", "Check again", false, cx)
                                .debug_selector(|| "btn:sandbox-probe-again".into())
                                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                                    this.probe_engine(again.clone(), cx)
                                })),
                        ),
                    );
            }
        }
        out
    }

    /// Incus and Firecrab: looks where the open form's sandboxes run for what setting it up
    /// would do.
    fn plan_setup(&mut self, p: &SandboxProvider, cx: &mut Context<Self>) {
        let t = target(p);
        self.sandboxes.setup = Some((t.clone(), None));
        let manager = self.vcx.services.manager.clone();
        let p = p.clone();
        cx.spawn(async move |this, cx| {
            let found = plan(&manager, &p).await.map_err(|e| e.message);
            let _ = this.update(cx, |this, cx| {
                if let Some((at, now)) = &mut this.sandboxes.setup
                    && *at == t
                {
                    *now = Some(found);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// What setting Incus or Firecrab up would do, before its check: `None` once there is
    /// nothing to do.
    fn setup_part(
        &mut self,
        p: &SandboxProvider,
        manager: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let t = tokens(cx);
        let at = match host(&p.ssh) {
            "" => manager.map_or(HERE.to_owned(), str::to_owned),
            h => h.to_owned(),
        };
        let name = vendor(p.kind).name;
        let (of, found) = self.sandboxes.setup.clone()?;
        if of != target(p) {
            return None;
        }
        let again = p.clone();
        let check_again = tbtn_label("sbx-setup-again", "Check again", false, cx)
            .debug_selector(|| "btn:sandbox-setup-again".into())
            .on_click(
                cx.guarded_listener(move |this, _, _, cx| this.probe_engine(again.clone(), cx)),
            );
        let s = match found {
            None => {
                return Some(
                    div()
                        .debug_selector(|| "sandbox-setup=looking".into())
                        .child(status_head(Head::Muted, format!("Checking {at}…"), cx)),
                );
            }
            Some(Err(e)) => {
                return Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(status_head(Head::Bad, format!("Can't reach {at}"), cx))
                        .child(failure(&e, cx))
                        .child(div().flex().child(check_again)),
                );
            }
            Some(Ok(s)) if s.commands.is_empty() && s.blocked.is_empty() => return None,
            Some(Ok(s)) => s,
        };
        let found = SandboxLive {
            running: self.sandboxes.setting_up,
            lines: s.found.clone(),
        };
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .debug_selector(|| "sandbox-setup=needed".into())
            .child(status_head(
                Head::Bad,
                format!("{name} is not ready on {at}"),
                cx,
            ))
            .child(live_lines(&found, cx));
        if !s.blocked.is_empty() {
            return Some(
                out.child(failure(&s.blocked, cx))
                    .child(div().flex().child(check_again)),
            );
        }
        let mut lines = div().flex().flex_col().gap(px(2.));
        for c in &s.commands {
            let sel = format!("sandbox-setup-command={c}");
            lines = lines.child(
                div()
                    .debug_selector(move || sel.clone())
                    .child(Text::from_spans(vec![code(c.clone(), cx)]).break_anywhere()),
            );
        }
        out = out
            .child(
                text(match p.kind {
                    SandboxKind::Incus => {
                        format!("Install runs exactly these commands as root on {at}:")
                    }
                    _ => format!("Install runs exactly these commands on {at} as your ssh user:"),
                })
                .size(12.)
                .color(t.text),
            )
            .child(note(false, cx).child(lines));
        let remote = manager.is_some() && !s.sudo;
        for n in s
            .notes
            .iter()
            .filter(|n| !(remote && n.contains("opens a terminal")))
        {
            out = out.child(text(n.clone()).size(12.).leading(1.4).color(t.muted));
        }
        if remote {
            let m = manager.unwrap_or_default();
            let spans = vec![
                span(format!(
                    "sudo needs a password there. Run this in a terminal on {m} (the Manager): "
                )),
                code(s.terminal.clone(), cx),
            ];
            out = out.child(
                Text::from_spans(spans)
                    .size(12.5)
                    .leading(1.45)
                    .color(t.text),
            );
            return Some(out.child(div().flex().child(check_again)));
        }
        let busy = self.sandboxes.saving || self.sandboxes.setting_up;
        let (p2, s2) = (p.clone(), s.clone());
        let all = s.commands.join("\n");
        let copy = tbtn_label("sbx-setup-copy", "Copy commands", false, cx)
            .debug_selector(|| "btn:sandbox-setup-copy".into())
            .on_click(cx.guarded_listener(move |_, _, _, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(all.clone()));
                toast(ToastKind::Success, "Copied", cx);
            }));
        let install = tbtn_label("sbx-setup-install", "Install", busy, cx)
            .debug_selector(|| "btn:sandbox-setup-install".into())
            .when(!busy, |d| {
                d.on_click(cx.guarded_listener(move |this, _, _, cx| {
                    this.install_setup(p2.clone(), s2.clone(), cx)
                }))
            });
        if self.sandboxes.setting_up {
            let doing = match s.sudo {
                true => format!("Installing on {at}. This can take a few minutes; Recur checks again when it finishes."),
                false => "Running in a terminal on the Terminals page. Enter your password there; Recur checks again when it finishes.".to_owned(),
            };
            out = out.child(text(doing).size(12.).color(t.muted));
        }
        Some(
            out.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(install)
                    .child(copy)
                    .child(check_again),
            ),
        )
    }

    /// Runs the shown commands: over ssh when sudo asks no password, else in a terminal here,
    /// where the person types it. Then looks again.
    fn install_setup(&mut self, p: SandboxProvider, s: SandboxSetup, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        if s.sudo {
            let (ssh, commands) = (p.ssh.clone(), s.commands.clone());
            let t = target(&p);
            // Not `saving`: this can take minutes, and Connect and the rest stay usable.
            self.sandboxes.setting_up = true;
            self.sandboxes.error.clear();
            let kind = p.kind;
            cx.spawn(async move |this, cx| {
                let done = match kind {
                    SandboxKind::Firecrab => manager.set_up_firecrab(&ssh, &commands).await,
                    _ => manager.set_up_incus(&ssh, &commands).await,
                };
                let _ = this.update(cx, |this, cx| {
                    this.sandboxes.setting_up = false;
                    match done {
                        Ok(done) => {
                            this.sandboxes.setup = Some((t, Some(Ok(done))));
                            this.probe_engine(p, cx);
                        }
                        Err(e) => this.sandboxes.error = e.message,
                    }
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
            return;
        }
        let terminal = self.vcx.services.terminal.clone();
        let state = self.vcx.state.clone();
        self.sandboxes.setting_up = true;
        self.sandboxes.error.clear();
        cx.spawn(async move |this, cx| {
            let opened = async {
                let term = terminal.open_terminal(GLOBAL_TERMINALS, 120, 32).await?;
                terminal
                    .set_terminal_title(&term.id, &format!("Installing {}", vendor(p.kind).name))
                    .await?;
                terminal
                    .write_terminal(&term.id, &format!("{}\r", s.terminal))
                    .await?;
                terminal
                    .set_active_terminal(GLOBAL_TERMINALS, &term.id)
                    .await
            };
            if let Err(e) = opened.await {
                let _ = this.update(cx, |this, cx| {
                    this.sandboxes.setting_up = false;
                    this.sandboxes.error = e.message;
                    cx.notify();
                });
                return;
            }
            cx.update(|cx| {
                state.update(cx, |s, cx| s.dispatch_menu_action("view:terminals", cx));
            });
            // Until it is done there, or for as long as anyone types a password.
            for _ in 0..300 {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let now = plan(&manager, &p).await;
                let done = now.as_ref().is_ok_and(|n| n.commands.is_empty());
                let open = this.update(cx, |this, cx| {
                    let same = this
                        .sandboxes
                        .provider
                        .as_ref()
                        .is_some_and(|o| target(o) == target(&p));
                    if same && done {
                        this.sandboxes.setting_up = false;
                        this.probe_engine(p.clone(), cx);
                    }
                    same && !done
                });
                if !open.unwrap_or(false) {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.sandboxes.setting_up = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_provider(&mut self, cx: &mut Context<Self>) {
        let Some(mut p) = self.sandboxes.provider.clone() else {
            return;
        };
        p.team = self.field_value("sbx-p-team", cx);
        p.project = self.field_value("sbx-p-project", cx);
        p.server = self.field_value("sbx-p-server", cx);
        if self.fields.contains_key("sbx-p-region") {
            p.region = self.field_value("sbx-p-region", cx);
        }
        if self.fields.contains_key("sbx-p-image") {
            p.image = self.field_value("sbx-p-image", cx);
        }
        let name = self.field_value("sbx-p-name", cx);
        p.name = match name.trim().is_empty() {
            true => suggested(&p, &self.here(cx)),
            false => name,
        };
        let key = self.field_value("sbx-p-key", cx);
        let manager = self.vcx.services.manager.clone();
        self.sandbox_call(
            async move { manager.save_sandbox_provider(&p, &key).await },
            |this, id, cx| {
                this.close_provider(cx);
                this.drop_form(Form::Place, cx);
                this.check_sandboxes(&id, cx);
            },
            cx,
        );
    }

    // ---- profiles ----

    /// Opens a profile's form (drivers and specs).
    pub fn open_profile(&mut self, p: SandboxProfile, cx: &mut Context<Self>) {
        self.close_profile(cx);
        self.sandboxes.custom_size = size_of(&p).is_none();
        self.sandboxes.profile = Some(p);
        self.open_form(Form::Profile, cx);
    }

    pub(super) fn close_profile(&mut self, cx: &mut Context<Self>) {
        self.drop_fields("sbx-f-");
        self.sandboxes.error.clear();
        self.sandboxes.removing.clear();
        self.sandboxes.profile = None;
        cx.notify();
    }

    fn edit_profile(&mut self, f: impl FnOnce(&mut SandboxProfile), cx: &mut Context<Self>) {
        if let Some(p) = &mut self.sandboxes.profile {
            f(p);
        }
        cx.notify();
    }

    fn choice<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        now: T,
        all: &[(T, &'static str)],
        set: fn(&mut SettingsView, T),
        cx: &mut Context<Self>,
    ) -> Div {
        let mut s = seg(cx);
        for (v, label) in all {
            let v = *v;
            let sel = format!("btn:{id}-{label}");
            s = s.child(
                seg_btn(
                    SharedString::from(format!("{id}-{label}")),
                    *label,
                    v == now,
                    false,
                    11.,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .tab_index(0)
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    set(this, v);
                    cx.notify();
                })),
            );
        }
        s
    }

    /// Minutes a field says, or `or` while it says none.
    fn minutes_in(&self, key: &str, or: i64, cx: &gpui_kit::App) -> i64 {
        let typed = self.field_value(key, cx);
        typed.trim().parse().unwrap_or(or)
    }

    /// The open profile's form, in the modal.
    pub(super) fn profile_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        let (Some(p), Some(_)) = (self.sandboxes.profile.clone(), self.sandboxes.set.as_ref())
        else {
            return Parts {
                title: "Profile".to_owned(),
                body: body().pb(px(16.)).child(
                    text("The Manager is not connected.")
                        .size(12.)
                        .color(tokens(cx).muted),
                ),
                foot: None,
            };
        };
        let t = tokens(cx);
        let mut list = vec![self.text_row("sbx-f-name", "Name", &p.name, "Large", window, cx)];

        let custom = self.sandboxes.custom_size;
        let now = match custom {
            true => None,
            false => size_of(&p),
        };
        let mut sizes = seg(cx);
        for (label, cpus) in SIZES
            .iter()
            .map(|(l, c, m)| (*l, Some((*c, *m))))
            .chain([("Custom", None)])
        {
            let on = match cpus {
                Some(_) => now == Some(label),
                None => custom,
            };
            let sel = format!("btn:sbx-size-{label}");
            sizes = sizes.child(
                seg_btn(
                    SharedString::from(format!("sbx-size-{label}")),
                    label,
                    on,
                    false,
                    11.,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .tab_index(0)
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    match cpus {
                        Some((c, m)) => {
                            this.sandboxes.custom_size = false;
                            this.drop_fields("sbx-f-cpus");
                            this.drop_fields("sbx-f-memory");
                            this.edit_profile(|p| (p.cpus, p.memory_mb) = (c, m), cx);
                        }
                        None => this.sandboxes.custom_size = true,
                    }
                    cx.notify();
                })),
            );
        }
        let nearest =
            "Providers with fixed sizes use the closest one (Sprites always have 8 CPUs).";
        let about = match custom {
            true => nearest.to_owned(),
            false => format!(
                "{} CPUs, {} GB memory. {nearest}",
                p.cpus,
                p.memory_mb / 1024
            ),
        };
        list.push(
            Row::new()
                .child(copy("sbx-f-size", "Size", Some(vec![span(about)]), cx))
                .child(sizes),
        );
        if custom {
            let gb = (p.memory_mb as f64 / 1024.).to_string();
            let cpus = p.cpus.to_string();
            list.push(self.num_row("sbx-f-cpus", "CPUs", None, &cpus, "", window, cx));
            list.push(self.num_row("sbx-f-memory", "Memory", None, &gb, "GB", window, cx));
        }

        let words = |key: &str, or: i64| minutes(self.minutes_in(key, or, cx));
        let (idle, run, cap) = (
            words("sbx-f-idle", p.idle_min),
            words("sbx-f-run", p.run_min),
            words("sbx-f-cap", p.cap_min),
        );
        let alone = format!("sandbox-stops-after={run}");
        for (key, label, about, value) in [
            (
                "sbx-f-idle",
                "Sleep after idle",
                format!(
                    "With Recur open, sleep after {idle} with no agent activity. The disk is kept."
                ),
                p.idle_min,
            ),
            (
                "sbx-f-run",
                "Run time with Recur closed",
                format!(
                    "Stop after {run}, or sooner on providers that report when the agent finishes."
                ),
                p.run_min,
            ),
            (
                "sbx-f-cap",
                "Max run time",
                format!("Stop after {cap} of continuous running, even mid-task."),
                p.cap_min,
            ),
        ] {
            let value = value.to_string();
            list.push(self.num_row(key, label, Some(about), &value, "min", window, cx));
        }
        list.push(
            Row::new()
                .child(copy(
                    "sbx-finish",
                    "When finished",
                    Some(vec![span(
                        "Sleep keeps the disk. Delete removes the sandbox once the workspace is backed up.",
                    )]),
                    cx,
                ))
                .child(self.choice(
                    "sbx-finish",
                    p.delete_finished,
                    &[(false, "Sleep"), (true, "Delete after backup")],
                    |this, v| this.edit_profile_now(|p| p.delete_finished = v),
                    cx,
                )),
        );

        let network = match p.network {
            SandboxNetwork::Default => {
                "GitHub, common package registries and toolchain installers over TLS, plus the domains below."
            }
            SandboxNetwork::Only => "Only the domains below.",
            SandboxNetwork::Open => "Any host. A prompt-injected agent could exfiltrate the code.",
        };
        list.push(
            Row::new()
                .child(copy(
                    "sbx-network",
                    "Network",
                    Some(vec![span(network)]),
                    cx,
                ))
                .child(self.choice(
                    "sbx-network",
                    p.network,
                    &[
                        (SandboxNetwork::Default, "Default"),
                        (SandboxNetwork::Only, "Allowlist"),
                        (SandboxNetwork::Open, "Open"),
                    ],
                    |this, v| this.edit_profile_now(|p| p.network = v),
                    cx,
                )),
        );
        if p.network != SandboxNetwork::Open {
            let domains = p.domains.join(", ");
            list.push(self.text_row(
                "sbx-f-domains",
                "Domains",
                &domains,
                "example.com, *.example.org",
                window,
                cx,
            ));
        }

        let ask = p.ask;
        let about = match ask {
            true => {
                "A pending approval keeps the sandbox awake until you answer or it reaches its max run time."
            }
            false => {
                "Agents run commands without asking. The sandbox and its network rule are the safeguard."
            }
        };
        list.push(
            Row::new()
                .child(copy(
                    "sbx-ask",
                    "Require approval for commands",
                    Some(vec![span(about)]),
                    cx,
                ))
                .child(ctrl().child(
                    tog("sbx-ask", "require approval for commands", ask, false, cx).on_click(
                        cx.guarded_listener(move |this, _, _, cx| {
                            this.edit_profile(|p| p.ask = !ask, cx)
                        }),
                    ),
                )),
        );
        let saving = self.sandboxes.saving;
        let new = p.id.is_empty();
        let form = rows(ROWS, list, window, cx).debug_selector(move || alone.clone());
        let asking = !new && self.sandboxes.removing == p.id;
        let foot = match asking {
            true => {
                let remove = p.id.clone();
                foot(
                    vec![
                        danger_btn("sandbox-profile-remove-yes", true, saving, cx)
                            .debug_selector(|| "btn:sandbox-profile-remove-yes".into())
                            .on_click(cx.guarded_listener(move |this, _, _, cx| {
                                this.sandboxes.removing.clear();
                                let (manager, id) =
                                    (this.vcx.services.manager.clone(), remove.clone());
                                this.sandbox_call(
                                    async move { manager.delete_sandbox_profile(&id).await },
                                    |this, (), cx| this.drop_form(Form::Profile, cx),
                                    cx,
                                );
                            }))
                            .child(button_label("Remove", 12., weight::MEDIUM))
                            .into_any_element(),
                        tbtn_label("sandbox-profile-remove-no", "Cancel", false, cx)
                            .debug_selector(|| "btn:sandbox-profile-remove-no".into())
                            .on_click(cx.guarded_listener(|this, _, _, cx| {
                                this.sandboxes.removing.clear();
                                cx.notify();
                            }))
                            .into_any_element(),
                    ],
                    Some(
                        text(format!(
                            "Remove {}? New workspaces will no longer offer it.",
                            p.name
                        ))
                        .size(12.5)
                        .color(t.coral)
                        .into_any_element(),
                    ),
                )
            }
            false => {
                let remove = p.id.clone();
                let left = (!new).then(|| {
                    danger_btn("sandbox-profile-remove", false, false, cx)
                        .debug_selector(|| "btn:sandbox-profile-remove".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.sandboxes.removing.clone_from(&remove);
                            cx.notify();
                        }))
                        .child(button_label("Remove profile…", 12., weight::MEDIUM))
                        .into_any_element()
                });
                let go = go_button("sandbox-profile-save", "Save", saving, cx)
                    .debug_selector(|| "btn:sandbox-profile-save".into())
                    .when(!saving, |d| {
                        d.on_click(cx.guarded_listener(|this, _, _, cx| this.save_profile(cx)))
                    });
                foot(
                    vec![go.into_any_element(), cancel_button(cx).into_any_element()],
                    left,
                )
            }
        };
        Parts {
            title: match new {
                true => "New profile".to_owned(),
                false => format!("Edit {}", p.name),
            },
            body: body()
                .gap(px(18.))
                .pb(px(12.))
                .debug_selector(|| "set-row:sandbox-profile-form".into())
                .child(desc(
                    "sandbox-profile-form",
                    vec![span(
                        "CPU, memory, run time and network access for a sandbox. Every provider can use every profile.",
                    )],
                    cx,
                ))
                .child(form)
                .when_error(&self.sandboxes.error, cx),
            foot: Some(foot),
        }
    }

    fn edit_profile_now(&mut self, f: impl FnOnce(&mut SandboxProfile)) {
        if let Some(p) = &mut self.sandboxes.profile {
            f(p);
        }
    }

    fn save_profile(&mut self, cx: &mut Context<Self>) {
        let Some(mut p) = self.sandboxes.profile.clone() else {
            return;
        };
        let number = |this: &Self, key: &str, cx: &gpui_kit::App| {
            this.field_value(key, cx)
                .trim()
                .parse::<f64>()
                .unwrap_or(0.)
        };
        p.name = self.field_value("sbx-f-name", cx);
        if self.sandboxes.custom_size {
            p.cpus = number(self, "sbx-f-cpus", cx) as i64;
            p.memory_mb = (number(self, "sbx-f-memory", cx) * 1024.) as i64;
        }
        p.idle_min = number(self, "sbx-f-idle", cx) as i64;
        p.run_min = number(self, "sbx-f-run", cx) as i64;
        p.cap_min = number(self, "sbx-f-cap", cx) as i64;
        if self.fields.contains_key("sbx-f-domains") {
            let domains = self.field_value("sbx-f-domains", cx);
            let domains = domains.split([',', ' ', '\n']).map(str::trim);
            p.domains = domains
                .filter(|d| !d.is_empty())
                .map(str::to_owned)
                .collect();
        }
        let manager = self.vcx.services.manager.clone();
        self.sandbox_call(
            async move { manager.save_sandbox_profile(&p).await },
            |this, _, cx| this.drop_form(Form::Profile, cx),
            cx,
        );
    }

    // ---- limits ----

    fn sandbox_limits_group(
        &mut self,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = &set.limits;
        let used = span_words(set.used);
        let mut list = Vec::new();
        for (key, label, about, value) in [
            (
                "sbx-l-once",
                "Sandboxes at once",
                "New sandboxes wait while this many are running.".to_owned(),
                l.at_once,
            ),
            (
                "sbx-l-month",
                "Hours a month",
                format!(
                    "{used} used this month across all sandboxes. At the limit, none start or wake, and running ones sleep when their agents finish. 0 means no limit."
                ),
                l.month_hours,
            ),
        ] {
            let value = value.to_string();
            let input = self.bound_field(
                key,
                &value,
                FieldOpts {
                    align_right: true,
                    ..FieldOpts::default()
                },
                window,
                cx,
            );
            let sel = format!("inp:{label}");
            list.push(
                Row::new()
                    .child(copy(key, label, Some(vec![span(about)]), cx))
                    .child(
                        ctrl().child(
                            div()
                                .w(px(80.))
                                .flex()
                                .debug_selector(move || sel.clone())
                                .child(inp(&input, &"".into(), InpStyle::BASE, window, cx)),
                        ),
                    ),
            );
        }
        settings_group("grp-sandbox-limits", "Limits")
            .child(rows(ROWS, list, window, cx))
            .into_any_element()
    }

    pub(crate) fn sandbox_limit_field(
        &mut self,
        key: &str,
        ev: crate::field::FieldEvent,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        use crate::field::FieldEvent as E;
        if !matches!(ev, E::Blur | E::Change) {
            return;
        }
        let Some(set) = &self.sandboxes.set else {
            return;
        };
        let mut l: SandboxLimits = set.limits.clone();
        let Ok(n) = value.trim().parse::<i64>() else {
            return cx.notify();
        };
        match key {
            "sbx-l-once" => l.at_once = n,
            _ => l.month_hours = n,
        }
        if l == set.limits {
            return;
        }
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            let saved = manager.set_sandbox_limits(&l);
            recur_view_core::call(cx, saved, "Could not change the limit").await;
            let _ = this.update(cx, |this, cx| this.refresh_sandboxes(cx));
        })
        .detach();
    }

    // ---- what nobody has a record of ----

    fn orphans_group(
        &mut self,
        set: &SandboxSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if set.orphans.is_empty() {
            return None;
        }
        let mut list = Vec::new();
        for o in &set.orphans {
            let at = set.providers.iter().find(|p| p.id == o.provider);
            let at = at.map(|p| p.name.clone()).unwrap_or_default();
            let state = match o.running {
                true => "running",
                false => "asleep",
            };
            let armed = self.sandboxes.removing == o.name;
            let (provider, name) = (o.provider.clone(), o.name.clone());
            let of = match o.label.is_empty() {
                true => String::new(),
                false => format!(
                    " Created for {}.",
                    recur_domain::readable_workspace_id(&o.label)
                ),
            };
            let said = match armed {
                true => "Delete this sandbox and its disk? Unsaved work is lost.".to_owned(),
                false => format!(
                    "{at} · {state}. Recur created it but no longer tracks it. It may contain unsaved work.{of}"
                ),
            };
            let ask = name.clone();
            let controls = match armed {
                true => ctrl()
                    .gap(px(8.))
                    .child(
                        danger_btn(
                            SharedString::from(format!("sandbox-orphan-x:{}", o.name)),
                            true,
                            false,
                            cx,
                        )
                        .debug_selector(|| "btn:sandbox-orphan-delete".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.sandboxes.removing.clear();
                            let manager = this.vcx.services.manager.clone();
                            let (p, n) = (provider.clone(), name.clone());
                            this.sandbox_call(
                                async move { manager.delete_sandbox_orphan(&p, &n).await },
                                |_, (), _| {},
                                cx,
                            );
                        }))
                        .child(button_label("Delete", 12., weight::MEDIUM)),
                    )
                    .child(
                        tbtn_label(
                            SharedString::from(format!("sandbox-orphan-no:{}", o.name)),
                            "Cancel",
                            false,
                            cx,
                        )
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.sandboxes.removing.clear();
                            cx.notify();
                        })),
                    ),
                false => ctrl().child(
                    danger_btn(
                        SharedString::from(format!("sandbox-orphan-ask:{}", o.name)),
                        false,
                        false,
                        cx,
                    )
                    .debug_selector(|| "btn:sandbox-orphan-delete".into())
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        this.sandboxes.removing.clone_from(&ask);
                        cx.notify();
                    }))
                    .child(button_label("Delete…", 12., weight::MEDIUM)),
                ),
            };
            list.push(
                Row::new()
                    .id(SharedString::from(format!("sandbox-orphan:{}", o.name)))
                    .child(copy(
                        &format!("sandbox-orphan:{}", o.name),
                        o.name.clone(),
                        Some(vec![span(said)]),
                        cx,
                    ))
                    .child(controls),
            );
        }
        Some(
            settings_group("grp-sandbox-orphans", "Untracked sandboxes")
                .child(rows(ROWS, list, window, cx))
                .into_any_element(),
        )
    }
}

trait WhenError {
    fn when_error(self, error: &str, cx: &gpui_kit::App) -> Self;
}

impl WhenError for Div {
    fn when_error(self, error: &str, cx: &gpui_kit::App) -> Self {
        if error.is_empty() {
            return self;
        }
        let sel = format!("sandbox-form-error={error}");
        self.child(
            field_msg("sandbox-form-error", error, Some(false), cx)
                .debug_selector(move || sel.clone()),
        )
    }
}

/// A vendor's mark beside `body`.
fn with_mark(id: &str, body: Div, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_start()
        .gap(px(12.))
        .child(
            div()
                .flex_none()
                .pt(px(1.))
                .child(provider_icon(id).size(px(16.)).color(hsla(t.text))),
        )
        .child(body)
}

/// Why something does not work: the words of what failed, then what to do, as an error of the
/// Manager says them (split by an empty line). Either may be missing.
fn failure(error: &str, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    let (said, next) = match error.split_once("\n\n") {
        Some((said, next)) => (said, next),
        None => ("", error),
    };
    let sel = format!("sandbox-error={error}");
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .debug_selector(move || sel.clone())
        .when(!said.is_empty(), |d| {
            d.child(
                text(said.to_owned())
                    .mono()
                    .size(11.5)
                    .leading(1.45)
                    .color(t.coral)
                    .break_anywhere(),
            )
        })
        .when(!next.is_empty(), |d| {
            let spans = commands(next).into_iter().map(|(cmd, s)| match cmd {
                true => code(s.to_owned(), cx),
                false => span(s.to_owned()),
            });
            d.child(
                Text::from_spans(spans.collect())
                    .size(12.5)
                    .leading(1.45)
                    .color(t.text),
            )
        })
}

/// What a person runs, between backticks, apart from the words around it.
fn commands(s: &str) -> Vec<(bool, &str)> {
    let parts = s.split('`').enumerate();
    let parts = parts.filter(|(_, p)| !p.is_empty());
    parts.map(|(i, p)| (i % 2 == 1, p)).collect()
}

/// What a probe found, each line with its mark.
fn live_lines(l: &SandboxLive, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    let mut out = div().mt(px(8.)).flex().flex_col().gap(px(3.));
    for x in &l.lines {
        out = out.child(marked(x.as_assumed, format!("{}: {}", x.what, x.found), cx));
    }
    if l.running {
        out = out.child(text("Trying…").size(12.).color(t.faint));
    }
    out
}

/// The check on a person's own account: one line while it runs, then how it went and only
/// what did not go as assumed.
fn live_check(l: &SandboxLive, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    let checks: Vec<_> = l.lines.iter().filter(|x| x.what != "Cost").collect();
    let bad: Vec<_> = checks
        .iter()
        .filter(|x| x.as_assumed != Some(true))
        .collect();
    let (n, k) = (checks.len(), bad.len());
    let out = div().mt(px(8.)).flex().flex_col().gap(px(3.));
    if l.running {
        let failed = if k > 0 {
            format!(", {k} failed")
        } else {
            String::new()
        };
        return out.child(
            text(format!("Checking… {n} done{failed}"))
                .size(12.)
                .color(t.faint),
        );
    }
    if n == 0 {
        return out;
    }
    if k == 0 {
        return out.child(marked(Some(true), format!("All {n} checks passed"), cx));
    }
    let mut out = out.child(marked(Some(false), format!("{k} of {n} checks failed"), cx));
    for x in bad {
        out = out.child(marked(x.as_assumed, format!("{}: {}", x.what, x.found), cx));
    }
    out
}

fn marked(ok: Option<bool>, line: String, cx: &gpui_kit::App) -> Div {
    let t = tokens(cx);
    let (mark, color) = match ok {
        Some(true) => ("✓", t.emerald),
        Some(false) => ("✗", t.coral),
        None => ("·", t.faint),
    };
    let sel = format!("sandbox-line={line}");
    div()
        .flex()
        .gap(px(8.))
        .debug_selector(move || sel.clone())
        .child(
            div()
                .flex_none()
                .w(px(12.))
                .child(text(mark).size(12.).color(hsla(color))),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(text(line).size(12.).leading(1.4).color(t.muted)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_apart_from_words() {
        assert_eq!(
            commands("Run `ssh-add`, then `ssh box`."),
            [
                (false, "Run "),
                (true, "ssh-add"),
                (false, ", then "),
                (true, "ssh box"),
                (false, ".")
            ]
        );
        assert_eq!(commands("plain"), [(false, "plain")]);
    }

    #[test]
    fn a_profile_in_a_line() {
        let p = SandboxProfile::default();
        assert_eq!(
            profile_line(&p),
            "Small: 2 CPU, 4 GB · stops 1 h after Recur closes · default network · no approvals"
        );
    }
}
