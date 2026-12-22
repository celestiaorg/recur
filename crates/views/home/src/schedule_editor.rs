//! The New / Edit schedule modal, opened from anywhere through
//! `AppState::schedule_editor`. It shares New workspace's chrome; a save bumps
//! `schedulesVersion` so the lists refresh.

use recur_ui::guard::Guarded;
use recur_view_core::{ObserveState as _, Topics, place_id};
use std::time::Duration;

use gpui_kit::base::input::{InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
    relative,
};
use recur_domain::{BranchChoice, ScheduledPrompt, Settings, machine_of};
use recur_engine::view::loops::{
    LoopInfo, PolicyInfo, default_loop_id, default_policy_id, enabled_loops, enabled_policies,
    fallback_loops, fallback_policies,
};
use recur_services::api::NEW_SANDBOX;
use recur_ui::fonts::weight;
use recur_ui::logic::date_time::Kind as DateTimeKind;
use recur_ui::shadow::with_shadow;
use recur_ui::style::{MODAL_SHADOW, button_label, modal_panel, modal_scrim, nt_esc_hint, outline};
use recur_ui::text::{LineHeight, Span, Text, TextStyled, span, text};
use recur_ui::widgets::{
    DateTimeEvent, DateTimeField, DateTimeStyle, PicBox, Select, SelectEvent, SelectOption,
    TriggerStyle, project_pic,
};
use recur_ui::{IconName, Theme, icon};
use recur_view_chat::pickers::{LoopPolicyEvent, LoopPolicyPickers, ModelPickers, PickerEvent};
use recur_view_core::format::format_medium_short_in;
use recur_view_core::models::{FlagMap, flags_for_model, normalize_flags};
use recur_view_core::modes::{
    CatalogModel, ChatMode, is_mode_default_selection, resolved_default_for_mode,
};
use recur_view_core::{ScheduleEditorRequest, ViewContext};

use crate::dialog::{cycle, window_keys};
use crate::new_task::{picker_trigger, project_options, simplify_chip};
use crate::runs_on::{machines, picked, runs_on_select, set_up_first, sync_runs_on};

const LOOP_PLACEHOLDER: &str = "What should the workflow work on each run?";
const AGENT_PLACEHOLDER: &str =
    "What should the agent do each run? e.g. review yesterday's commits for missing tests";
/// The preview's debounce.
const PREVIEW_DELAY: Duration = Duration::from_millis(250);

/// `scheduleName`: a new schedule is titled from the prompt's first non-blank line.
pub fn schedule_name(prompt: &str) -> String {
    prompt
        .split('\n')
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(60)
        .collect()
}

/// The runtime's IANA zone (`Intl.DateTimeFormat().resolvedOptions().timeZone`).
pub fn local_time_zone() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into())
}

/// `Intl.supportedValuesOf('timeZone')` as WebKit lists it, from the OS tz database.
pub fn supported_time_zones() -> &'static [String] {
    static ZONES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    ZONES.get_or_init(|| {
        let dir = std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".into());
        let read = |f: &str| std::fs::read_to_string(format!("{dir}/{f}")).unwrap_or_default();
        parse_time_zones(&read("zone.tab"), &read("tzdata.zi"))
    })
}

/// Every `zone.tab` zone (CLDR keeps one per country even where tzdata made it a link) and
/// every other `tzdata.zi` zone with a region, plus `UTC` (ECMA-402 folds `Etc/UTC` and
/// `Etc/GMT` into it; `CST6CDT` and the other region-less zones are links since tzdata 2024b),
/// sorted.
fn parse_time_zones(zone_tab: &str, tzdata_zi: &str) -> Vec<String> {
    let tab = zone_tab
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split('\t').nth(2));
    let zi = tzdata_zi
        .lines()
        .filter_map(|l| l.strip_prefix("Z ")?.split(' ').next());
    let mut zones: Vec<String> = tab
        .chain(zi)
        .filter(|z| z.contains('/') && !matches!(*z, "Etc/UTC" | "Etc/GMT"))
        .map(str::to_string)
        .chain(["UTC".to_string()])
        .collect();
    zones.sort();
    zones.dedup();
    zones
}

/// `timeZoneOptions`: the runtime's zones plus UTC, the local zone and the draft's (so an edit
/// round-trips), sorted, labeled without underscores and grouped by region.
pub fn time_zone_options(draft_zone: &str, local: &str) -> Vec<(String, String, String)> {
    let mut zones: std::collections::BTreeSet<&str> =
        supported_time_zones().iter().map(String::as_str).collect();
    zones.insert("UTC");
    if !local.is_empty() {
        zones.insert(local);
    }
    if !draft_zone.is_empty() {
        zones.insert(draft_zone);
    }
    zones
        .into_iter()
        .map(|z| {
            let label = z.replace('_', " ");
            let group = match z.split_once('/') {
                Some((r, _)) => r.to_string(),
                None => "Other".into(),
            };
            (z.to_string(), label, group)
        })
        .collect()
}

/// `nextLabel`.
pub fn next_label(d: &ScheduledPrompt, preview: &[i64], busy: bool, error: &str) -> String {
    if !error.is_empty() {
        return error
            .strip_prefix("Error:")
            .map(str::trim_start)
            .unwrap_or(error)
            .to_string();
    }
    if busy {
        return "Checking…".into();
    }
    if d.cadence == "cron" && d.cron.trim() == "@reboot" {
        return "Runs when Recur starts".into();
    }
    if d.is_watch() {
        return "Runs on each event".into();
    }
    match preview.first() {
        Some(at) => format!("Next {}", format_medium_short_in(*at, &d.time_zone)),
        None => String::new(),
    }
}

/// `open(req)`: the draft for a request (a new schedule's defaults, or a copy of the edited
/// one with legacy daily / weekday cadences folded into cron).
pub fn draft_for(
    req: &ScheduleEditorRequest,
    projects: &[recur_domain::Project],
    settings: Option<&recur_domain::Settings>,
    models: &[CatalogModel],
    local_zone: &str,
) -> ScheduledPrompt {
    let mut d = match &req.schedule {
        Some(p) => p.clone(),
        None => {
            let target = req
                .project_id
                .as_ref()
                .and_then(|id| projects.iter().find(|p| &p.id == id))
                .or(projects.first());
            let defaults = resolved_default_for_mode("ask", settings, models);
            ScheduledPrompt {
                project_id: target.map(|p| p.id.clone()).unwrap_or_default(),
                base_branch: target.map(|p| p.base_branch.clone()).unwrap_or_default(),
                mode: "ask".into(),
                model: defaults.model,
                flags: defaults.flags,
                simplify: Some(settings.is_none_or(|s| s.simplify_enabled())),
                cadence: "cron".into(),
                cron: "0 9 * * MON-FRI".into(),
                loop_id: default_loop_id(settings),
                policy_id: default_policy_id(settings, &default_loop_id(settings)),
                time: "09:00".into(),
                time_zone: local_zone.to_string(),
                ..Default::default()
            }
        }
    };
    let flags: FlagMap = d.flags.clone();
    d.flags = normalize_flags(&flags_for_model(models, &d.model), Some(&flags));
    if d.simplify.is_none() {
        d.simplify = Some(settings.is_none_or(|s| s.simplify_enabled()));
    }
    if d.loop_id.is_empty() {
        d.loop_id = default_loop_id(settings);
    }
    if d.policy_id.is_empty() {
        d.policy_id = default_policy_id(settings, &d.loop_id);
    }
    if d.cadence == "daily" || d.cadence == "weekdays" {
        let mut hm = d.time.split(':').map(|x| x.parse::<i64>().unwrap_or(0));
        let (hour, minute) = (hm.next().unwrap_or(0), hm.next().unwrap_or(0));
        d.cron = format!(
            "{minute} {hour} * * {}",
            if d.cadence == "weekdays" {
                "MON-FRI"
            } else {
                "*"
            }
        );
        d.cadence = "cron".into();
    }
    d
}

pub struct ScheduleEditor {
    vcx: ViewContext,
    focus: FocusHandle,
    draft: Option<ScheduledPrompt>,
    busy: bool,
    error: String,
    cron_help: bool,
    preview: Vec<i64>,
    preview_error: String,
    preview_busy: bool,
    preview_key: Option<(String, String, String, String, String, String)>,
    preview_task: Option<Task<()>>,
    branches: Vec<BranchChoice>,
    branches_loading: bool,
    /// The machine and the project.
    branch_key: Option<(String, String)>,
    branch_task: Option<Task<()>>,
    models: Vec<CatalogModel>,
    loops: Vec<LoopInfo>,
    policies: Vec<PolicyInfo>,
    seen_settings: Option<Option<recur_domain::Settings>>,
    seen_rev: u64,
    local_zone: String,
    return_focus: Option<FocusHandle>,
    prompt: Entity<TextareaState>,
    cron: Entity<InputState>,
    watch: Entity<InputState>,
    date: Entity<DateTimeField>,
    time: Entity<DateTimeField>,
    repo_sel: Entity<Select>,
    branch_sel: Entity<Select>,
    runs_on_sel: Entity<Select>,
    repeat_sel: Entity<Select>,
    zone_sel: Entity<Select>,
    mode_sel: Entity<Select>,
    loop_pickers: Entity<LoopPolicyPickers>,
    model_pickers: Entity<ModelPickers>,
    help_focus: FocusHandle,
    simplify_focus: FocusHandle,
    go_focus: FocusHandle,
    hover_x: bool,
    hover_field: Option<&'static str>,
    prompt_ph: &'static str,
    _subs: Vec<Subscription>,
}

impl Focusable for ScheduleEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `.sc-in[type=date|time]`: 12px, 6px padding in a 24px box, `--muted` until hovered or
/// focused, with a dark picker (`color-scheme: dark`).
fn sc_dt_style(lit: bool, cx: &App) -> DateTimeStyle {
    let t = Theme::of(cx).tokens;
    DateTimeStyle {
        color: if lit { t.text } else { t.muted },
        size: 12.,
        tabular: false,
        pad_x: 6.,
        height: 24.,
        dark: true,
    }
}

/// `.sc-in`: a 24px borderless field, `--muted` until hover or focus fill it `--pane-2`.
fn sc_in(
    input: &Entity<InputState>,
    placeholder: &str,
    mono: bool,
    width: Option<f32>,
    hovered: bool,
    window: &Window,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let t = Theme::of(cx).tokens;
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    let lit = focused || hovered;
    let family = if mono {
        recur_ui::fonts::Family::Mono
    } else {
        recur_ui::fonts::Family::Ui
    };
    let field = div().flex().items_center().h(px(24.)).px(px(6.)).child(
        recur_ui::style::text_field(
            input,
            &SharedString::from(placeholder.to_string()),
            t.faint,
            family,
            12.,
            window,
            cx,
        )
        .text_color(Hsla::from(if lit { t.text } else { t.muted })),
    );
    let el = div()
        .id(SharedString::from(format!("sc-in-{placeholder}")))
        .relative()
        .flex()
        .flex_none()
        .h(px(24.))
        .rounded(px(6.))
        .when(lit, |d| d.bg(Hsla::from(t.pane_2)));
    match width {
        // A fractional width (`24ch`) stays exact: a leaf that long, the field over it.
        Some(w) => el
            .child(div().flex_none().w(px(w)))
            .child(div().absolute().inset_0().child(field)),
        None => el.child(field),
    }
}

impl ScheduleEditor {
    pub fn new(vcx: &ViewContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt = cx.new(|cx| TextareaState::new(window, cx));
        let field =
            |window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx));
        let cron = field(window, cx);
        let watch = field(window, cx);
        let date = cx.new(|cx| {
            DateTimeField::new("sc-date", DateTimeKind::Date, sc_dt_style(false, cx), cx)
        });
        let time = cx.new(|cx| {
            DateTimeField::new("sc-time", DateTimeKind::Time, sc_dt_style(false, cx), cx)
        });
        let mk =
            |label: &'static str, searchable: bool, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    let s = Select::new(Vec::new(), window, cx)
                        .label(label)
                        .menu_variant(recur_ui::logic::menu_space::MenuVariant::Wide);
                    if searchable { s.searchable() } else { s }
                })
            };
        let repo_sel = mk("Repository", false, window, cx);
        let branch_sel = mk("Base branch", true, window, cx);
        branch_sel.update(cx, |s, cx| s.set_icon(Some(IconName::GitBranch), cx));
        let runs_on_sel = runs_on_select(window, cx);
        let ghost = TriggerStyle {
            no_outline: true,
            kb_ring: true,
            ..Default::default()
        };
        let repeat_sel = cx.new(|cx| {
            Select::new(
                vec![
                    SelectOption::new("cron", "Cron")
                        .icon(IconName::RotateCwFadingClock)
                        .hint("Repeat on a cron expression"),
                    SelectOption::new("once", "Once")
                        .icon(IconName::ClockFading)
                        .hint("Run once at a date and time"),
                    SelectOption::new("watch", "Watch")
                        .icon(IconName::Eye)
                        .hint("Run on each line a command prints"),
                ],
                window,
                cx,
            )
            .label("Repeat")
            .ghost()
            .trigger_style(ghost.clone())
        });
        let zone_sel = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label("Time zone")
                .ghost()
                .searchable()
                .trigger_style(ghost.clone())
        });
        let mode_sel = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label("Mode")
                .ghost()
                .up()
                .trigger_style(ghost.clone())
        });
        let loop_pickers = cx.new(|cx| LoopPolicyPickers::new(true, true, true, window, cx));
        loop_pickers.update(cx, |l, cx| l.set_kb_ring(true, cx));
        let model_pickers = cx.new(|cx| ModelPickers::new(true, true, window, cx));
        model_pickers.update(cx, |m, cx| m.set_trigger_style(ghost.clone(), cx));
        let subs = vec![
            window_keys(cx, Self::on_key),
            cx.observe_state_in(&vcx.state, Topics::ALL, window, |this, _, window, cx| {
                this.sync(window, cx)
            }),
            cx.guarded_subscribe(&prompt, |this, area, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(d) = this.draft.as_mut()
                {
                    d.prompt = area.read(cx).value().to_string();
                    cx.notify();
                }
            }),
            cx.guarded_subscribe(&cron, |this, f, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(d) = this.draft.as_mut()
                {
                    d.cron = f.read(cx).value().to_string();
                    this.preview_effect(cx);
                }
            }),
            cx.guarded_subscribe(&watch, |this, f, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(d) = this.draft.as_mut()
                {
                    d.watch_command = f.read(cx).value().to_string();
                    this.preview_effect(cx);
                }
            }),
            cx.guarded_subscribe(&date, |this, _, ev: &DateTimeEvent, cx| {
                let DateTimeEvent::Change(v) = ev;
                if let Some(d) = this.draft.as_mut() {
                    d.date = v.clone();
                    this.preview_effect(cx);
                    cx.notify();
                }
            }),
            cx.guarded_subscribe(&time, |this, _, ev: &DateTimeEvent, cx| {
                let DateTimeEvent::Change(v) = ev;
                if let Some(d) = this.draft.as_mut() {
                    d.time = v.clone();
                    this.preview_effect(cx);
                    cx.notify();
                }
            }),
            cx.guarded_subscribe(&repo_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.choose_project(v, cx);
                }
            }),
            cx.guarded_subscribe(&runs_on_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.run_on(picked(v), cx);
                }
            }),
            cx.guarded_subscribe(&branch_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev
                    && let Some(d) = this.draft.as_mut()
                {
                    d.base_branch = v.to_string();
                    cx.notify();
                }
            }),
            cx.guarded_subscribe(&repeat_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev
                    && let Some(d) = this.draft.as_mut()
                {
                    d.cadence = v.to_string();
                    this.preview_effect(cx);
                }
            }),
            cx.guarded_subscribe(&zone_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev
                    && let Some(d) = this.draft.as_mut()
                {
                    d.time_zone = v.to_string();
                    this.preview_effect(cx);
                }
            }),
            cx.guarded_subscribe(&mode_sel, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.pick_mode(ChatMode::from_key(v), cx);
                }
            }),
            cx.guarded_subscribe(&loop_pickers, |this, _, ev: &LoopPolicyEvent, cx| {
                let policy = match ev {
                    LoopPolicyEvent::Loop(id) => default_policy_id(this.settings(cx), id),
                    LoopPolicyEvent::Policy(_) => String::new(),
                };
                if let Some(d) = this.draft.as_mut() {
                    match ev {
                        LoopPolicyEvent::Loop(id) => {
                            (d.loop_id, d.policy_id) = (id.clone(), policy)
                        }
                        LoopPolicyEvent::Policy(id) => d.policy_id = id.clone(),
                    }
                }
                cx.notify();
            }),
            cx.guarded_subscribe(&model_pickers, |this, _, ev: &PickerEvent, cx| {
                if let Some(d) = this.draft.as_mut() {
                    match ev {
                        PickerEvent::Model(r, f) => {
                            d.model = r.clone();
                            d.flags = f.clone();
                        }
                        PickerEvent::Flags(f) => d.flags = f.clone(),
                    }
                }
                cx.notify();
            }),
        ];
        let models = vcx.state.read(cx).peek_model_catalog().to_vec();
        let mut me = ScheduleEditor {
            vcx: vcx.clone(),
            focus: cx.focus_handle(),
            draft: None,
            busy: false,
            error: String::new(),
            cron_help: false,
            preview: Vec::new(),
            preview_error: String::new(),
            preview_busy: false,
            preview_key: None,
            preview_task: None,
            branches: Vec::new(),
            branches_loading: false,
            branch_key: None,
            branch_task: None,
            models,
            loops: fallback_loops(),
            policies: fallback_policies(),
            seen_settings: None,
            seen_rev: 0,
            local_zone: local_time_zone(),
            return_focus: None,
            prompt,
            cron,
            watch,
            date,
            time,
            repo_sel,
            branch_sel,
            runs_on_sel,
            repeat_sel,
            zone_sel,
            mode_sel,
            loop_pickers,
            model_pickers,
            help_focus: cx.focus_handle().tab_stop(true),
            simplify_focus: cx.focus_handle().tab_stop(true),
            go_focus: cx.focus_handle().tab_stop(true),
            hover_x: false,
            hover_field: None,
            prompt_ph: "",
            _subs: subs,
        };
        me.sync(window, cx);
        me
    }

    fn hover(&mut self, on: bool, name: &'static str, cx: &mut Context<Self>) {
        if on {
            self.hover_field = Some(name);
        } else if self.hover_field == Some(name) {
            self.hover_field = None;
        }
        cx.notify();
    }

    pub fn draft(&self) -> Option<&ScheduledPrompt> {
        self.draft.as_ref()
    }

    pub fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    // ---- effects ----

    /// The request effect (open on `scheduleEditor`), the settings effect (refresh catalogs).
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let req = self.vcx.state.read(cx).schedule_editor.clone();
        if let Some(req) = req {
            self.vcx
                .state
                .update(cx, |s, cx| s.set_schedule_editor(None, cx));
            self.open(req, window, cx);
            return;
        }
        if self.draft.is_some() {
            let settings = self.settings(cx).cloned();
            let rev = self.vcx.state.read(cx).model_catalog_rev();
            if self.seen_settings.as_ref() != Some(&settings) || self.seen_rev != rev {
                self.seen_settings = Some(settings);
                self.seen_rev = rev;
                self.refresh_catalogs(cx);
            }
        }
    }

    /// `refreshCatalogs`: loops and policies, then the model catalog (normalizing the draft's
    /// flags against it).
    fn refresh_catalogs(&mut self, cx: &mut Context<Self>) {
        let id = self.place(cx);
        let on = id.clone();
        let (loops, load) = self.vcx.state.update(cx, |s, cx| {
            (s.load_loops(&id, cx), s.load_model_catalog_on(&id, cx))
        });
        cx.spawn(async move |this, cx| {
            let (loops, policies) = loops.await;
            let _ = this.update(cx, |m, cx| {
                if m.place(cx) == id {
                    m.loops = loops;
                    m.policies = policies;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let models = load.await;
            let _ = this.update(cx, |m, cx| {
                if m.place(cx) != on {
                    return;
                }
                if let Some(d) = m.draft.as_mut() {
                    let flags: FlagMap = d.flags.clone();
                    d.flags = normalize_flags(&flags_for_model(&models, &d.model), Some(&flags));
                }
                m.models = models;
                cx.notify();
            });
        })
        .detach();
    }

    fn project_id(&self) -> String {
        let d = self.draft.as_ref();
        d.map(|d| d.project_id.clone()).unwrap_or_default()
    }

    /// The machine the schedule runs on: its own once it is saved.
    fn runs_on(&self, cx: &App) -> String {
        match &self.draft {
            Some(d) if !d.id.is_empty() => machine_of(&d.id).unwrap_or_default().to_owned(),
            Some(d) => {
                let s = self.vcx.state.read(cx);
                match s.runs_on(&d.project_id) {
                    key if key.starts_with(NEW_SANDBOX) => {
                        s.place(&d.project_id).unwrap_or_default()
                    }
                    key => key,
                }
            }
            None => String::new(),
        }
    }

    /// [`Self::runs_on`] as an id.
    fn place(&self, cx: &App) -> String {
        place_id(&self.runs_on(cx))
    }

    fn settings<'a>(&self, cx: &'a App) -> Option<&'a Settings> {
        self.vcx.state.read(cx).settings_on(&self.place(cx))
    }

    fn branches_effect(&mut self, cx: &mut Context<Self>) {
        let id = self
            .draft
            .as_ref()
            .map(|d| d.project_id.clone())
            .unwrap_or_default();
        let key = (self.runs_on(cx), id.clone());
        if id.is_empty() || self.branch_key.as_ref() == Some(&key) {
            return;
        }
        let services = match set_up_first(&id, &key.0, self.vcx.state.read(cx)) {
            Some(_) => Ok(self.vcx.services.clone()),
            None => self.vcx.services.at(&key.0, &id),
        };
        self.branch_key = Some(key);
        self.branches.clear();
        self.branches_loading = true;
        self.branch_task = Some(cx.spawn(async move |this, cx| {
            let r = async { services?.projects.list_branches(&id).await }.await;
            let _ = this.update(cx, |m, cx| {
                match r {
                    Ok(rows) => m.branches = rows,
                    Err(e) => m.error = format!("Error: {}", e.message),
                }
                m.branches_loading = false;
                cx.notify();
            });
        }));
    }

    /// The preview effect: the next runs, 250ms after the timing settles.
    fn preview_effect(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.draft.as_ref() else {
            return;
        };
        let key = (
            d.cadence.clone(),
            d.cron.clone(),
            d.date.clone(),
            d.time.clone(),
            d.time_zone.clone(),
            d.watch_command.clone(),
        );
        if self.preview_key.as_ref() == Some(&key) {
            return;
        }
        self.preview_key = Some(key);
        let timing = ScheduledPrompt {
            cadence: d.cadence.clone(),
            cron: d.cron.clone(),
            date: d.date.clone(),
            time: d.time.clone(),
            time_zone: d.time_zone.clone(),
            watch_command: d.watch_command.clone(),
            ..Default::default()
        };
        self.preview.clear();
        self.preview_error.clear();
        self.preview_busy = true;
        cx.notify();
        let services = self.vcx.services.clone();
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PREVIEW_DELAY).await;
            let r = services.projects.preview_scheduled_prompt(&timing).await;
            let _ = this.update(cx, |m, cx| {
                match r {
                    Ok(times) => m.preview = times,
                    Err(e) => m.preview_error = format!("Error: {}", e.message),
                }
                m.preview_busy = false;
                cx.notify();
            });
        }));
    }

    // ---- actions ----

    fn open(&mut self, req: ScheduleEditorRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.return_focus = window.focused(cx);
        self.error.clear();
        self.cron_help = false;
        let (projects, settings) = {
            let s = self.vcx.state.read(cx);
            let wanted = req.schedule.as_ref().map(|p| &p.project_id);
            let id = wanted.or(req.project_id.as_ref());
            let target = s.projects.iter().find(|p| Some(&p.id) == id);
            let id = target.or(s.projects.first()).map_or("", |p| &p.id);
            self.models = s.peek_model_catalog_on(id).to_vec();
            (s.projects.clone(), s.settings_on(id).cloned())
        };
        let d = draft_for(
            &req,
            &projects,
            settings.as_ref(),
            &self.models,
            &self.local_zone,
        );
        let (prompt, cron, watch, date, time) = (
            d.prompt.clone(),
            d.cron.clone(),
            d.watch_command.clone(),
            d.date.clone(),
            d.time.clone(),
        );
        self.draft = Some(d);
        self.prompt
            .update(cx, |s, cx| s.set_value(prompt, window, cx));
        self.cron.update(cx, |s, cx| s.set_value(cron, window, cx));
        self.watch
            .update(cx, |s, cx| s.set_value(watch, window, cx));
        self.date.update(cx, |s, cx| s.set_value(&date, cx));
        self.time.update(cx, |s, cx| s.set_value(&time, cx));
        self.branch_key = None;
        self.preview_key = None;
        self.seen_settings = Some(self.settings(cx).cloned());
        self.seen_rev = self.vcx.state.read(cx).model_catalog_rev();
        self.refresh_catalogs(cx);
        self.branches_effect(cx);
        self.preview_effect(cx);
        let h = self.prompt.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&h, cx));
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.finish(window, cx);
    }

    /// The draft is gone: focus goes back where it was before the modal opened.
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.draft = None;
        self.preview_task = None;
        self.branch_task = None;
        match self.return_focus.take() {
            Some(h) => window.focus(&h, cx),
            None => window.blur(cx),
        }
        cx.notify();
    }

    fn choose_project(&mut self, id: &str, cx: &mut Context<Self>) {
        let base = self
            .vcx
            .state
            .read(cx)
            .project(id)
            .map(|p| p.base_branch.clone())
            .unwrap_or_default();
        let from = self.place(cx);
        let Some(d) = self.draft.as_mut() else {
            return;
        };
        if !d.id.is_empty() {
            return;
        }
        d.project_id = id.to_string();
        d.base_branch = base;
        let to = self.place(cx);
        self.moved(&from, &to, cx);
        self.branches_effect(cx);
        cx.notify();
    }

    /// Picks the machine (drivers and specs).
    pub fn run_on(&mut self, key: &str, cx: &mut Context<Self>) {
        let (from, project) = (self.place(cx), self.project_id());
        self.vcx
            .state
            .update(cx, |s, cx| s.set_runs_on(&project, key, cx));
        let to = self.place(cx);
        self.moved(&from, &to, cx);
        self.branches_effect(cx);
        cx.notify();
    }

    /// The draft's models, workflow and policy are those of the machine it runs on.
    fn moved(&mut self, from: &str, to: &str, cx: &mut Context<Self>) {
        let Some(d) = self.draft.as_mut() else {
            return;
        };
        if from != to {
            let state = self.vcx.state.read(cx);
            let settings = state.settings_on(to).cloned();
            self.models = state.peek_model_catalog_on(to).to_vec();
            let def = resolved_default_for_mode(
                ChatMode::from_key(&d.mode).key(),
                settings.as_ref(),
                &self.models,
            );
            d.model = def.model;
            d.flags = def.flags;
            d.loop_id = default_loop_id(settings.as_ref());
            d.policy_id = default_policy_id(settings.as_ref(), &d.loop_id);
            self.seen_settings = Some(settings);
            self.refresh_catalogs(cx);
        }
    }

    /// `pickMode`: follow the new mode's default model only while on the old mode's default.
    fn pick_mode(&mut self, m: ChatMode, cx: &mut Context<Self>) {
        let settings = self.settings(cx).cloned();
        let models = self.models.clone();
        let Some(d) = self.draft.as_mut() else {
            return;
        };
        let flags: FlagMap = d.flags.clone();
        if is_mode_default_selection(
            ChatMode::from_key(&d.mode).key(),
            &d.model,
            &flags,
            settings.as_ref(),
            &models,
        ) {
            let def = resolved_default_for_mode(m.key(), settings.as_ref(), &models);
            d.model = def.model;
            d.flags = def.flags;
        }
        d.mode = m.key().to_string();
        cx.notify();
    }

    pub fn can_save(&self, cx: &App) -> bool {
        let Some(d) = &self.draft else {
            return false;
        };
        !d.prompt.trim().is_empty()
            && !self.vcx.state.read(cx).offline(&self.place(cx))
            && !d.model.is_empty()
            && !d.base_branch.is_empty()
            && !self.branches_loading
            && !self.preview_busy
            && self.preview_error.is_empty()
            && (d.mode != "loop" || (!d.loop_id.is_empty() && !d.policy_id.is_empty()))
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_save(cx) || self.busy {
            return;
        }
        let Some(d) = &self.draft else {
            return;
        };
        let mut p = d.clone();
        if p.name.trim().is_empty() {
            p.name = schedule_name(&p.prompt);
        } else {
            p.name = p.name.trim().to_string();
        }
        self.busy = true;
        self.error.clear();
        cx.notify();
        let (services, key) = (self.vcx.services.clone(), self.runs_on(cx));
        let missing = set_up_first(&p.project_id, &key, self.vcx.state.read(cx)).is_some();
        cx.spawn_in(window, async move |this, cx| {
            let r = async {
                if missing {
                    let there = services.manager.ensure_project(&key, &p.project_id);
                    p.project_id = there.await?;
                }
                let there = services.at(&key, &p.project_id)?;
                there.projects.save_scheduled_prompt(&p).await
            }
            .await;
            let _ = this.update_in(cx, |m, window, cx| {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.vcx.state.update(cx, |s, cx| s.bump_schedules_version(cx));
                        m.finish(window, cx);
                    }
                    Err(e) => m.error = format!("Error: {}", e.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn prompt(&self) -> &Entity<TextareaState> {
        &self.prompt
    }

    /// The dialog's Tab stops in DOM order (disabled controls and `tabindex=-1` skipped).
    pub fn stops(&self, cx: &App) -> Vec<FocusHandle> {
        let Some(d) = &self.draft else {
            return Vec::new();
        };
        let mut v = Vec::new();
        if d.id.is_empty() {
            v.push(self.repo_sel.focus_handle(cx));
        }
        if !self.branches_loading && !self.branches.is_empty() {
            v.push(self.branch_sel.focus_handle(cx));
        }
        if d.id.is_empty() && !machines(&d.project_id, self.vcx.state.read(cx)).is_empty() {
            v.push(self.runs_on_sel.focus_handle(cx));
        }
        v.push(self.prompt.read(cx).focus_handle(cx));
        v.push(self.repeat_sel.focus_handle(cx));
        if d.cadence == "once" {
            v.extend(self.date.read(cx).focus_handles());
            v.extend(self.time.read(cx).focus_handles());
        } else if d.is_watch() {
            v.push(self.watch.read(cx).focus_handle(cx));
        } else {
            v.push(self.cron.read(cx).focus_handle(cx));
            v.push(self.help_focus.clone());
        }
        if !d.is_watch() {
            v.push(self.zone_sel.focus_handle(cx));
        }
        v.push(self.mode_sel.focus_handle(cx));
        if d.mode == "loop" {
            v.extend(self.loop_pickers.read(cx).focus_handles(cx));
        } else {
            v.extend(self.model_pickers.read(cx).focus_handles(cx));
        }
        v.push(self.simplify_focus.clone());
        if self.can_save(cx) && !self.busy {
            v.push(self.go_focus.clone());
        }
        v
    }

    fn any_select_open(&self, cx: &App) -> bool {
        [
            &self.repo_sel,
            &self.branch_sel,
            &self.runs_on_sel,
            &self.repeat_sel,
            &self.zone_sel,
            &self.mode_sel,
        ]
        .iter()
        .any(|s| s.read(cx).is_open())
            || self.date.read(cx).picker_open()
            || self.loop_pickers.read(cx).is_open(cx)
            || self.model_pickers.read(cx).is_open(cx)
    }

    /// The window keydown listener (capture): ⌘. cycles the mode, Escape closes an open menu,
    /// then the cron help, then the modal; Tab cycles the dialog; ⌘↵ in the prompt saves.
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.draft else {
            return;
        };
        let m = &ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();
        let cmd = m.platform || m.control;
        if cmd && !m.shift && !m.alt && key == "." {
            cx.stop_propagation();
            let next = ChatMode::from_key(&d.mode).cycle(false, false);
            self.pick_mode(next, cx);
            return;
        }
        if key == "escape" {
            if self.any_select_open(cx) {
                return;
            }
            cx.stop_propagation();
            if self.cron_help {
                self.cron_help = false;
                cx.notify();
            } else {
                self.close(window, cx);
            }
            return;
        }
        if key == "tab" && !m.platform && !m.control && !m.alt {
            if self.any_select_open(cx) {
                return;
            }
            cx.stop_propagation();
            let stops = self.stops(cx);
            let at = stops.iter().position(|h| h.is_focused(window));
            if let Some(i) = cycle(stops.len(), at, m.shift) {
                window.focus(&stops[i], cx);
                cx.notify();
            }
            return;
        }
        if key == "enter" && cmd && self.prompt.read(cx).focus_handle(cx).is_focused(window) {
            cx.stop_propagation();
            self.submit(window, cx);
        }
    }

    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.draft.clone() else {
            return;
        };
        let t = Theme::of(cx).tokens;
        let vw = f32::from(window.viewport_size().width);
        let (projects, settings) = {
            let s = self.vcx.state.read(cx);
            (s.projects.clone(), self.settings(cx).cloned())
        };
        let repo_opts = project_options(&projects);
        let project = projects.iter().find(|p| p.id == d.project_id).cloned();
        let slot: recur_ui::widgets::select::IconSlot = match project {
            Some(r) => std::rc::Rc::new(move |_, _| {
                project_pic(r.pic.clone(), r.color.clone(), r.name.clone(), PicBox::NT)
                    .into_any_element()
            }),
            None => {
                std::rc::Rc::new(|_, _| icon(IconName::Folder).size(px(14.)).into_any_element())
            }
        };
        let trig = picker_trigger(&t, vw);
        let editing = !d.id.is_empty();
        let pid = d.project_id.clone();
        self.repo_sel.update(cx, |s, cx| {
            s.set_options(repo_opts, cx);
            if s.value().as_ref() != pid {
                s.set_value(pid, cx);
            }
            s.set_icon_slot(Some(slot), cx);
            s.set_disabled(editing.then_some(t.pane), cx);
            if s.trigger() != &trig {
                s.set_trigger_style(trig.clone(), cx);
            }
        });
        let branch_opts: Vec<SelectOption> = self
            .branches
            .iter()
            .map(|b| SelectOption::new(b.name.clone(), b.name.clone()).group(b.group.clone()))
            .collect();
        let disabled = self.branches_loading || branch_opts.is_empty();
        let base = d.base_branch.clone();
        self.branch_sel.update(cx, |s, cx| {
            s.set_options(branch_opts, cx);
            if s.value().as_ref() != base {
                s.set_value(base, cx);
            }
            s.set_disabled(disabled.then_some(t.pane), cx);
            if s.trigger() != &trig {
                s.set_trigger_style(trig.clone(), cx);
            }
        });
        let places = machines(&d.project_id, self.vcx.state.read(cx));
        sync_runs_on(&self.runs_on_sel, &places, &self.runs_on(cx), &trig, cx);
        self.runs_on_sel
            .update(cx, |s, cx| s.set_disabled(editing.then_some(t.pane), cx));
        let cadence = d.cadence.clone();
        self.repeat_sel.update(cx, |s, cx| {
            if s.value().as_ref() != cadence {
                s.set_value(cadence, cx);
            }
        });
        let zones: Vec<SelectOption> = time_zone_options(&d.time_zone, &self.local_zone)
            .into_iter()
            .map(|(v, l, g)| SelectOption::new(v, l).group(g))
            .collect();
        let zone = d.time_zone.clone();
        self.zone_sel.update(cx, |s, cx| {
            s.set_options(zones, cx);
            if s.value().as_ref() != zone {
                s.set_value(zone, cx);
            }
        });
        let mode_opts: Vec<SelectOption> = ChatMode::options(false, false)
            .iter()
            .map(|m| {
                SelectOption::new(m.key(), m.label())
                    .icon(m.icon())
                    .tint(m.tint(&t))
                    .hint(m.hint())
            })
            .collect();
        let mode = ChatMode::from_key(&d.mode).key();
        self.mode_sel.update(cx, |s, cx| {
            s.set_options(mode_opts, cx);
            if s.value() != mode {
                s.set_value(mode, cx);
            }
        });
        if d.mode == "loop" {
            let loops = enabled_loops(&self.loops, settings.as_ref());
            let policies = enabled_policies(&self.policies, settings.as_ref());
            let (l, p) = (d.loop_id.clone(), d.policy_id.clone());
            self.loop_pickers.update(cx, |lp, cx| {
                lp.set(&l, &p, &loops, &policies, false, t.pane, cx)
            });
        } else {
            let models = self.models.clone();
            let flags: FlagMap = d.flags.clone();
            let model = d.model.clone();
            self.model_pickers
                .update(cx, |mp, cx| mp.set(models, &model, &flags, None, cx));
        }
        let ph = if d.mode == "loop" {
            LOOP_PLACEHOLDER
        } else {
            AGENT_PLACEHOLDER
        };
        let prompt_ph = std::mem::replace(&mut self.prompt_ph, ph);
        self.prompt.update(cx, |s, cx| {
            if prompt_ph != ph {
                s.set_placeholder(ph, window, cx);
            }
        });
        recur_ui::style::style_textarea(&self.prompt, t.faint, cx);
        // `.sc-in` is `--muted` until hovered or focused.
        let lit = self.hover_field == Some("cron")
            || self.cron.read(cx).focus_handle(cx).is_focused(window);
        recur_ui::style::style_text_input_fg(&self.cron, if lit { t.text } else { t.muted }, cx);
        let lit = self.hover_field == Some("watch")
            || self.watch.read(cx).focus_handle(cx).is_focused(window);
        recur_ui::style::style_text_input_fg(&self.watch, if lit { t.text } else { t.muted }, cx);
        for (name, f) in [("date", &self.date), ("time", &self.time)] {
            let lit = self.hover_field == Some(name) || f.read(cx).is_focused(window);
            let style = sc_dt_style(lit, cx);
            f.update(cx, |f, cx| f.set_style(style, cx));
        }
    }

    /// `.sc-tip`: the cron format help, 8px under the modal.
    fn cron_tip(&self, window: &Window, cx: &App) -> AnyElement {
        let t = Theme::of(cx).tokens;
        let c = |s: &str| -> Span { span(s.to_string()).mono().size(11.).color(t.text) };
        let para = Text::from_spans(vec![
            span("Cron").weight(600.).color(t.text),
            span(" is "),
            c("minute hour day month weekday"),
            span("; add a leading field for seconds. "),
            c("*"),
            span(" any, "),
            c(","),
            span(" list, "),
            c("-"),
            span(" range, "),
            c("/"),
            span(" step, names like "),
            c("MON"),
            span(" or "),
            c("JAN"),
            span("."),
        ])
        .id("sc-tip-p")
        .size(12.)
        .leading(1.45)
        .color(t.muted);
        let items: Vec<Vec<Span>> = vec![
            vec![
                c("*/15 9-17 * * MON-FRI"),
                span(" every 15 min, weekday hours"),
            ],
            vec![c("0 9,17 * * *"), span(" daily at 9am and 5pm")],
            vec![c("0 9 1,15 * *"), span(" 1st and 15th at 9am")],
            vec![
                c("@hourly"),
                span(" "),
                c("@daily"),
                span(" "),
                c("@weekly"),
                span(" "),
                c("@monthly"),
            ],
            vec![c("@every 2h30m"), span(" fixed interval")],
            vec![c("@reboot"), span(" when Recur starts")],
        ];
        let mut list = div().mt(px(8.)).pl(px(14.)).flex().flex_col();
        for (i, spans) in items.into_iter().enumerate() {
            list = list.child(
                div()
                    .mt(px(3.))
                    .relative()
                    .child(recur_content::render::block::disc_marker(
                        12.,
                        12. * 1.45,
                        t.muted,
                        window,
                    ))
                    .child(
                        Text::from_spans(spans)
                            .id(SharedString::from(format!("sc-tip-li{i}")))
                            .size(12.)
                            .leading(1.45)
                            .color(t.muted),
                    ),
            );
        }
        let card = recur_ui::style::card(t.pane_2, t.line_bright, 9.)
            .w(px(340.))
            .py(px(11.))
            .px(px(12.))
            .child(para)
            .child(list);
        div()
            .debug_selector(|| "sc-tip".into())
            .absolute()
            .top(relative(1.))
            .mt(px(8.))
            .left(px(14.))
            .child(with_shadow(card, &recur_ui::style::POPOVER_SHADOW, 9.))
            .into_any_element()
    }
}

impl ScheduleEditor {
    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(d) = self.draft.clone() else {
            return div().into_any_element();
        };
        let t = Theme::of(cx).tokens;
        self.sync_selects(window, cx);
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pt(px(12.))
            .px(px(14.))
            .min_h(px(44.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .min_w_0()
                    .flex_1()
                    .child(div().flex_none().child(self.repo_sel.clone()))
                    .child(div().flex_none().child(self.branch_sel.clone()))
                    .children(
                        (!machines(&self.project_id(), self.vcx.state.read(cx)).is_empty())
                            .then(|| div().flex_none().child(self.runs_on_sel.clone())),
                    ),
            )
            .child(
                div()
                    .id("sc-x")
                    .debug_selector(|| "sc-x".into())
                    .ml_auto()
                    .flex_none()
                    .cursor_pointer()
                    .on_hover(cx.guarded_listener(|m, h: &bool, _, cx| {
                        m.hover_x = *h;
                        cx.notify();
                    }))
                    .on_click(cx.guarded_listener(|m, _, window, cx| m.close(window, cx)))
                    .child(nt_esc_hint(self.hover_x, window, cx)),
            );

        // `.nt-in`: 14px / 1.55 in 18px 18px 12px padding, 148px tall.
        let body = div().relative().flex().flex_col().min_w_0().child(
            div()
                .debug_selector(|| "sc-prompt".into())
                .h(px(148.))
                .pt(px(18.))
                .px(px(18.))
                .pb(px(12.))
                .text_size(px(14.))
                .line_height(relative(1.55))
                .text_color(Hsla::from(t.text))
                .child(Textarea::new(&self.prompt)),
        );

        let mut when = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(px(2.))
            .pt(px(10.))
            .px(px(14.))
            .min_w_0()
            .child(div().flex_none().child(self.repeat_sel.clone()));
        if d.cadence == "once" {
            for (name, f, label) in [
                ("date", &self.date, "inp:Date"),
                ("time", &self.time, "inp:Time"),
            ] {
                let lit = self.hover_field == Some(name) || f.read(cx).is_focused(window);
                when = when.child(
                    div()
                        .id(name)
                        .debug_selector(move || label.into())
                        .flex_none()
                        .rounded(px(6.))
                        .when(lit, |d| d.bg(Hsla::from(t.pane_2)))
                        .child(f.clone())
                        .on_hover(
                            cx.guarded_listener(move |m, h: &bool, _, cx| m.hover(*h, name, cx)),
                        ),
                );
            }
        } else if d.is_watch() {
            let ch = recur_ui::font_metrics::zero_advance(&recur_ui::fonts::Family::Mono, 12.);
            when = when.child(
                sc_in(
                    &self.watch,
                    "tail -F app.log | grep --line-buffered ERR",
                    true,
                    Some(44. * ch),
                    self.hover_field == Some("watch"),
                    window,
                    cx,
                )
                .debug_selector(|| "inp:Watch command".into())
                .on_hover(cx.guarded_listener(|m, h: &bool, _, cx| m.hover(*h, "watch", cx))),
            );
        } else {
            // `.sc-cron { width: 24ch }` in the mono face, padding included (`border-box`).
            let ch = recur_ui::font_metrics::zero_advance(&recur_ui::fonts::Family::Mono, 12.);
            when = when.child(
                sc_in(
                    &self.cron,
                    "0 9 * * MON-FRI",
                    true,
                    Some(24. * ch),
                    self.hover_field == Some("cron"),
                    window,
                    cx,
                )
                .debug_selector(|| "inp:Cron expression".into())
                .on_hover(cx.guarded_listener(|m, h: &bool, _, cx| m.hover(*h, "cron", cx))),
            );
            let on = self.cron_help;
            let ring = recur_ui::style::is_focus_visible(&self.help_focus, window);
            let lit = on || ring;
            when = when.child(
                div()
                    .id("sc-help")
                    .debug_selector(move || format!("sc-help:{on}"))
                    .track_focus(&self.help_focus)
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .text_color(Hsla::from(if lit { t.muted } else { t.faint }))
                    .when(lit, |d| d.bg(Hsla::from(t.pane_2)))
                    .hover(move |s| s.bg(Hsla::from(t.pane_2)).text_color(Hsla::from(t.muted)))
                    .on_click(cx.guarded_listener(|m, _, _, cx| {
                        m.cron_help = !m.cron_help;
                        cx.notify();
                    }))
                    .child(icon(IconName::Info).size(px(14.))),
            );
        }
        if !d.is_watch() {
            when = when.child(div().flex_none().child(self.zone_sel.clone()));
        }
        let next = next_label(&d, &self.preview, self.preview_busy, &self.preview_error);
        let err = !self.preview_error.is_empty();
        when = when.child(
            div()
                .debug_selector({
                    let n = next.clone();
                    move || format!("sc-preview:{}={n}", if err { "alert" } else { "status" })
                })
                .ml_auto()
                .min_w_0()
                .child(
                    text(next)
                        .id("sc-preview")
                        .mono()
                        .size(10.)
                        .leading(1.45)
                        .tabular()
                        .color(if err { t.coral } else { t.faint })
                        .align(recur_ui::text::Align::Right)
                        .nowrap(),
                ),
        );

        let mut foot = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .pt(px(10.))
            .px(px(14.))
            .pb(px(14.))
            .min_w_0()
            .child(div().flex_none().child(self.mode_sel.clone()));
        if d.mode == "loop" {
            foot = foot.child(self.loop_pickers.clone());
        } else {
            foot = foot.child(self.model_pickers.clone());
        }
        let on = d.simplify.unwrap_or(true);
        let toggle = cx.guarded_listener(|m: &mut Self, _: &gpui_kit::ClickEvent, _, cx| {
            if let Some(d) = m.draft.as_mut() {
                d.simplify = Some(!d.simplify.unwrap_or(true));
            }
            cx.notify();
        });
        foot = foot.child(simplify_chip(
            "sc-simplify",
            on,
            &self.simplify_focus,
            toggle,
            window,
            cx,
        ));
        let state = self.vcx.state.read(cx);
        let offline = state.offline_reason(&self.project_id());
        let e = offline.unwrap_or_else(|| self.error.clone());
        if !e.is_empty() {
            foot = foot.child(
                div()
                    .debug_selector({
                        let e = e.clone();
                        move || format!("sc-preview:alert={e}")
                    })
                    .ml_auto()
                    .min_w_0()
                    .child(
                        text(e)
                            .id("sc-error")
                            .mono()
                            .size(10.)
                            .leading(1.45)
                            .color(t.coral)
                            .nowrap(),
                    ),
            );
        }
        let can = self.can_save(cx) && !self.busy;
        let editing = !d.id.is_empty();
        let mut go = recur_ui::style::primary_button("sc-go", (!can).then_some(t.pane), cx)
            .debug_selector(move || format!("sc-go:{}", if can { "on" } else { "off" }))
            .relative()
            .track_focus(&self.go_focus);
        go = if self.busy {
            go.child(button_label("Saving…", 13., weight::SEMIBOLD))
        } else {
            go.child(button_label(
                if editing { "Save schedule" } else { "Schedule" },
                13.,
                weight::SEMIBOLD,
            ))
            .child(
                recur_ui::kbd::kbd("⌘↵")
                    .size(12.)
                    .line_height(LineHeight::Normal)
                    .opacity(0.55),
            )
        };
        if can {
            go = go.on_click(cx.guarded_listener(|m, _, window, cx| m.submit(window, cx)));
        }
        if recur_ui::style::is_focus_visible(&self.go_focus, window) {
            go = go.child(outline(2., 2., 8., 0., t.amber));
        }
        foot = foot.child(go);

        let mut panel = modal_panel(cx)
            .relative()
            .w_full()
            .debug_selector(move || {
                format!(
                    "sc-modal:{}",
                    if editing {
                        "Edit schedule"
                    } else {
                        "New schedule"
                    }
                )
            })
            .child(head)
            .child(body)
            .child(when)
            .child(foot);
        if self.cron_help {
            panel = panel.child(self.cron_tip(window, cx));
        }
        let width = 640f32.min(f32::from(window.viewport_size().width) - 32.);
        let panel = with_shadow(panel, &MODAL_SHADOW, 16.)
            .id("sc-modal")
            .w(px(width))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        modal_scrim(window, panel)
            .id("v-schedule-editor")
            .debug_selector(|| "v-schedule-editor".into())
            .track_focus(&self.focus)
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.guarded_listener(|m, _, window, cx| m.close(window, cx)),
            )
            .into_any_element()
    }
}

impl Render for ScheduleEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

/// The window's schedule editor, for specs.
pub struct CurrentScheduleEditor(pub gpui_kit::WeakEntity<ScheduleEditor>);

impl gpui_kit::Global for CurrentScheduleEditor {}

impl ScheduleEditor {
    pub fn current(cx: &App) -> Option<Entity<ScheduleEditor>> {
        cx.try_global::<CurrentScheduleEditor>()
            .and_then(|c| c.0.upgrade())
    }
}

/// The overlay (`OverlaySlot::ScheduleEditor`).
pub fn build(vcx: &ViewContext, window: &mut Window, cx: &mut App) -> Entity<ScheduleEditor> {
    let e = cx.new(|cx| ScheduleEditor::new(vcx, window, cx));
    cx.set_global(CurrentScheduleEditor(e.downgrade()));
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_first_line() {
        assert_eq!(
            schedule_name("\n  New global schedule \nCheck"),
            "New global schedule"
        );
        assert_eq!(schedule_name(""), "");
        assert_eq!(schedule_name(&"x".repeat(80)).len(), 60);
    }

    #[test]
    fn zones_are_grouped_and_keep_the_draft() {
        let z = time_zone_options("Mars/Base", "America/New_York");
        assert!(
            z.iter().any(|(v, l, g)| v == "America/New_York"
                && l == "America/New York"
                && g == "America")
        );
        assert!(z.iter().any(|(v, _, g)| v == "UTC" && g == "Other"));
        assert!(z.iter().any(|(v, _, _)| v == "Mars/Base"));
        assert!(!z.iter().any(|(v, _, _)| v.starts_with("US/")));
        assert!(z.iter().any(|(v, _, g)| v == "Etc/GMT+5" && g == "Etc"));
        let mut sorted = z.clone();
        sorted.sort();
        assert_eq!(z, sorted);
    }

    #[test]
    fn zones_come_from_zone_tab_and_tzdata() {
        let tab = "# comment\nGH\t+0533-00013\tAfrica/Accra\nUS\t+404251-0740023\tAmerica/New_York\tEastern (most areas)\n";
        let zi = "# version 2026f\nZ Africa/Abidjan -0:16:8 - LMT 1912\nZ America/New_York -4:56:2 - LMT 1883 N 18 17u\nZ EST5EDT -5 u E%sT\nZ Etc/GMT 0 - GMT\nZ Etc/UTC 0 - UTC\nZ Etc/GMT+5 -5 - -05\nL Africa/Abidjan Africa/Bamako\n";
        assert_eq!(
            parse_time_zones(tab, zi),
            [
                "Africa/Abidjan",
                "Africa/Accra",
                "America/New_York",
                "Etc/GMT+5",
                "UTC"
            ]
        );
        assert_eq!(parse_time_zones("", ""), ["UTC"]);
    }

    #[test]
    fn next_label_reports_errors_and_reboot() {
        let mut d = ScheduledPrompt {
            cadence: "cron".into(),
            cron: "@reboot".into(),
            time_zone: "UTC".into(),
            ..Default::default()
        };
        assert_eq!(
            next_label(&d, &[], false, "Error: Invalid cron expression"),
            "Invalid cron expression"
        );
        assert_eq!(next_label(&d, &[], true, ""), "Checking…");
        assert_eq!(next_label(&d, &[], false, ""), "Runs when Recur starts");
        d.cron = "0 9 * * *".into();
        assert_eq!(
            next_label(&d, &[1_792_595_040_000], false, ""),
            "Next Oct 21, 2026 at 3:04 PM"
        );
    }

    #[test]
    fn legacy_cadences_fold_into_cron() {
        let req = ScheduleEditorRequest {
            project_id: None,
            schedule: Some(ScheduledPrompt {
                id: "s".into(),
                cadence: "weekdays".into(),
                time: "07:30".into(),
                ..Default::default()
            }),
        };
        let d = draft_for(&req, &[], None, &[], "UTC");
        assert_eq!(
            (d.cadence.as_str(), d.cron.as_str()),
            ("cron", "30 7 * * MON-FRI")
        );
        let fresh = draft_for(
            &ScheduleEditorRequest::default(),
            &[],
            None,
            &[],
            "Europe/Paris",
        );
        assert_eq!(fresh.cron, "0 9 * * MON-FRI");
        assert_eq!(fresh.time_zone, "Europe/Paris");
        assert_eq!(fresh.mode, "ask");
    }
}
