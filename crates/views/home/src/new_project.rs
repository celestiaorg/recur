//! The quick-create project modal (`newProjectOpen`). Picks a repository
//! (typed or through the folder dialog), names it after the folder until the user renames
//! it, suggests and lists its branches, and adds it; reopens New workspace afterwards when it
//! was opened from there. On another machine the folder is picked there, or cloned there from a
//! URL.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use recur_domain::{BranchChoice, MACHINE_SEP, Project, machine_of};
use recur_services::api::DirListing;
use recur_ui::field::{Field, FieldEvent, FieldOpts};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::set::{InpStyle, inp};
use recur_ui::shadow::with_shadow;
use recur_ui::style::{
    MODAL_SHADOW, Tbtn, TbtnSize, button_label, modal_panel, modal_scrim, nt_esc_hint, outline,
    primary_button, tbtn,
};
use recur_ui::text::{TextStyled, text};
use recur_ui::widgets::project_pic::project_pic_from_name;
use recur_ui::widgets::{Select, SelectEvent, SelectOption, ToastKind};
use recur_ui::{IconName, Theme, icon};
use recur_view_core::{ObserveState as _, Topics};
use recur_view_core::{ViewContext, call, toast};

use crate::dialog::{cycle, window_keys};

/// A Tab stop of the dialog, in DOM order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Machine,
    Source,
    Url,
    Path,
    Browse,
    Dirs,
    Hidden,
    Name,
    Branch,
    Group,
    Go,
}

/// The last path segment (`path.replace(/[/\\]+$/, '').split(/[/\\]/).pop()`).
pub fn base_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_string()
}

#[derive(Default)]
struct Dirs {
    list: DirListing,
    /// The row arrow keys are on; 0 is the parent folder.
    at: usize,
    loading: bool,
    error: String,
}

pub struct NewProjectModal {
    vcx: ViewContext,
    focus: FocusHandle,
    open: bool,
    path: Field,
    name: Field,
    /// The other machine it is on, "" for this one.
    machine: String,
    /// Clone `url` into the folder at `path` instead of adding that folder.
    clone: bool,
    url: Field,
    /// The folders shown to pick one of, while they are.
    dirs: Option<Dirs>,
    dirs_load: Option<Task<()>>,
    hidden: bool,
    error: String,
    base_branch: String,
    group_id: String,
    suggested_for: String,
    choices: Vec<BranchChoice>,
    picking: bool,
    saving: bool,
    auto_name: String,
    branch: Entity<Select>,
    group: Entity<Select>,
    on: Entity<Select>,
    source_focus: FocusHandle,
    dirs_focus: FocusHandle,
    dirs_scroll: ScrollHandle,
    hidden_focus: FocusHandle,
    browse_focus: FocusHandle,
    go_focus: FocusHandle,
    /// The control Tab last moved to (`.kb-focus`), cleared by a pointer press.
    kb: Option<Stop>,
    hover_x: bool,
    suggest_key: Option<String>,
    suggest: Option<Task<()>>,
    list_key: Option<(String, String)>,
    list: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Focusable for NewProjectModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl NewProjectModal {
    pub fn new(vcx: &ViewContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let branch = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label("Default branch")
                .searchable()
                .trigger_icon(IconName::GitBranch)
        });
        let group = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label("Project group")
                .trigger_icon(IconName::Folder)
        });
        let on = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label("Machine")
                .trigger_icon(IconName::Monitor)
        });
        let subs = vec![
            window_keys(cx, Self::on_key),
            cx.guarded_subscribe_in(&on, window, |this, _, ev: &SelectEvent, window, cx| {
                if let SelectEvent::Change(v) = ev {
                    let keep = v.to_string();
                    this.reset(window, cx);
                    this.machine = keep;
                    this.effects(cx);
                    cx.notify();
                }
            }),
            cx.observe_state_in(&vcx.state, Topics::ALL, window, |this, _, window, cx| {
                this.sync(window, cx)
            }),
            cx.guarded_subscribe(&branch, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.base_branch = v.to_string();
                    cx.notify();
                }
            }),
            cx.guarded_subscribe(&group, |this, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.group_id = v.to_string();
                    cx.notify();
                }
            }),
        ];
        let path = Field::new(
            "path".into(),
            FieldOpts::default(),
            Self::field_event,
            window,
            cx,
        );
        let name = Field::new(
            "name".into(),
            FieldOpts::default(),
            Self::field_event,
            window,
            cx,
        );
        let url = Field::new(
            "url".into(),
            FieldOpts::default(),
            Self::field_event,
            window,
            cx,
        );
        NewProjectModal {
            machine: String::new(),
            clone: false,
            url,
            dirs: None,
            dirs_load: None,
            hidden: false,
            error: String::new(),
            on,
            source_focus: cx.focus_handle().tab_stop(true),
            dirs_focus: cx.focus_handle().tab_stop(true),
            dirs_scroll: ScrollHandle::new(),
            hidden_focus: cx.focus_handle().tab_stop(true),
            vcx: vcx.clone(),
            focus: cx.focus_handle(),
            open: false,
            path,
            name,
            base_branch: String::new(),
            group_id: String::new(),
            suggested_for: String::new(),
            choices: Vec::new(),
            picking: false,
            saving: false,
            auto_name: String::new(),
            branch,
            group,
            browse_focus: cx.focus_handle().tab_stop(true),
            go_focus: cx.focus_handle().tab_stop(true),
            kb: None,
            hover_x: false,
            suggest_key: None,
            suggest: None,
            list_key: None,
            list: None,
            _subs: subs,
        }
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.vcx.state.read(cx).overlays.new_project;
        if open && !self.open {
            self.reset(window, cx);
            // `setTimeout(() => pathEl.focus(), 0)`.
            let f = gpui_kit::Focusable::focus_handle(self.path.input.read(cx), cx);
            window.focus(&f, cx);
        }
        if !open && self.open {
            self.suggest = None;
            self.list = None;
            // Focus inside the closed dialog falls back to the document (`body`).
            if self
                .stops(cx)
                .iter()
                .any(|s| self.handle(*s, cx).is_focused(window))
            {
                window.blur(cx);
            }
        }
        self.open = open;
        cx.notify();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.path.set("", window, cx);
        self.name.set("", window, cx);
        self.url.set("", window, cx);
        self.machine.clear();
        self.clone = false;
        self.dirs = None;
        self.dirs_load = None;
        self.error.clear();
        self.base_branch.clear();
        self.group_id.clear();
        self.suggested_for.clear();
        self.choices.clear();
        self.picking = false;
        self.saving = false;
        self.auto_name.clear();
        self.kb = None;
        self.suggest_key = None;
        self.suggest = None;
        self.list_key = None;
        self.list = None;
    }

    pub fn repo_path(&self, cx: &App) -> String {
        self.path.value(cx)
    }

    /// Types `path` into the Repository path field (drivers and specs).
    pub fn set_repo_path(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_repo_path(path, window, cx);
        self.effects(cx);
        cx.notify();
    }

    pub fn can_save(&self, cx: &App) -> bool {
        !self.path.value(cx).trim().is_empty()
            && !self.saving
            && !(self.clone && self.url.value(cx).trim().is_empty())
            && self.offline(cx).is_none()
    }

    /// An id of the chosen machine, which names only it.
    fn place(&self) -> String {
        match self.machine.as_str() {
            "" => String::new(),
            key => format!("{key}{MACHINE_SEP}"),
        }
    }

    fn offline(&self, cx: &App) -> Option<String> {
        self.vcx.state.read(cx).offline_reason(&self.place())
    }

    // ---- the folder picker ----

    /// Shows the folders of `path` on the chosen machine ("" is the home folder there) and
    /// takes it as the folder.
    fn open_dir(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let services = match self.vcx.services.on(&self.place()) {
            Ok(s) => s,
            Err(e) => {
                self.error = e.message;
                cx.notify();
                return;
            }
        };
        self.dirs.get_or_insert_default().loading = true;
        let hidden = self.hidden;
        self.dirs_load = Some(cx.spawn_in(window, async move |this, cx| {
            let r = services.projects.list_directories(&path, hidden).await;
            let _ = this.update_in(cx, |m, window, cx| {
                let Some(d) = m.dirs.as_mut() else { return };
                d.loading = false;
                d.error.clear();
                match r {
                    Ok(list) => {
                        d.at = usize::from(list.parent.is_empty());
                        let at = list.path.clone();
                        d.list = list;
                        m.dirs_scroll.set_offset(Default::default());
                        m.apply_repo_path(&at, window, cx);
                        m.effects(cx);
                    }
                    Err(e) => d.error = e.message,
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The folder row `at` opens: the parent first.
    fn dir_at(&self, at: usize) -> Option<String> {
        let d = self.dirs.as_ref()?;
        match at {
            0 => Some(d.list.parent.clone()).filter(|p| !p.is_empty()),
            i => d.list.dirs.get(i - 1).map(|e| e.path.clone()),
        }
    }

    fn dirs_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(d) = self.dirs.as_mut() else {
            return false;
        };
        match key {
            "down" => d.at = (d.at + 1).min(d.list.dirs.len()),
            "up" => {
                d.at =
                    d.at.saturating_sub(1)
                        .max(usize::from(d.list.parent.is_empty()))
            }
            "enter" | "right" => {
                let at = d.at;
                if let Some(p) = self.dir_at(at) {
                    self.open_dir(p, window, cx);
                }
                return true;
            }
            "left" | "backspace" => {
                if let Some(p) = self.dir_at(0) {
                    self.open_dir(p, window, cx);
                }
                return true;
            }
            _ => return false,
        }
        let row = d.at - usize::from(d.list.parent.is_empty()).min(d.at);
        self.dirs_scroll.scroll_to_item(row);
        cx.notify();
        true
    }

    fn field_event(
        &mut self,
        key: &str,
        ev: FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ev != FieldEvent::Input {
            cx.notify();
            return;
        }
        self.error.clear();
        if key == "path" {
            let v = self.path.value(cx);
            self.apply_repo_path(&v, window, cx);
        }
        self.effects(cx);
        cx.notify();
    }

    /// `applyRepoPath`: the name follows the folder until the user edits it.
    fn apply_repo_path(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.path.value(cx) != path {
            self.path.set(path, window, cx);
        }
        self.suggested_for.clear();
        if self.clone {
            return;
        }
        let base = base_name(path);
        let name = self.name.value(cx);
        if name.trim().is_empty() || name == self.auto_name {
            self.name.set(&base, window, cx);
            self.auto_name = base;
        }
    }

    /// The modal's two effects: suggest a base for a new path, and list its branches
    /// (again once the suggestion lands, preferring it).
    fn effects(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        let path = match self.clone {
            true => String::new(),
            false => self.path.value(cx).trim().to_string(),
        };
        let Ok(services) = self.vcx.services.on(&self.place()) else {
            return;
        };
        let want = (!path.is_empty() && path != self.suggested_for).then(|| path.clone());
        if want != self.suggest_key {
            self.suggest_key = want.clone();
            self.suggest = want.map(|path| {
                self.base_branch.clear();
                let s = services.clone();
                cx.spawn(async move |this, cx| {
                    let r = s.projects.suggest_base_branch(&path).await;
                    let _ = this.update(cx, |m, cx| {
                        match r {
                            Ok(b) if b.is_empty() => return,
                            Ok(b) => {
                                m.suggested_for = path;
                                if m.base_branch.is_empty() {
                                    m.base_branch = b;
                                }
                            }
                            Err(_) => {
                                m.suggested_for = path;
                                if m.base_branch.is_empty() {
                                    m.base_branch = "main".into();
                                }
                            }
                        }
                        m.effects(cx);
                        cx.notify();
                    });
                })
            });
        }
        let key = (path.clone(), self.suggested_for.clone());
        if self.list_key.as_ref() != Some(&key) {
            self.list_key = Some(key);
            if path.is_empty() {
                self.choices.clear();
                self.list = None;
            } else {
                let preferred = self.base_branch.trim().to_string();
                self.list = Some(cx.spawn(async move |this, cx| {
                    let r = services
                        .projects
                        .list_branches_for_path(&path, &preferred)
                        .await;
                    let _ = this.update(cx, |m, cx| {
                        m.choices = r.unwrap_or_default();
                        cx.notify();
                    });
                }));
            }
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.vcx.state.update(cx, |s, cx| s.close_new_project(cx));
    }

    /// `pickRepo`: the folder dialog, starting nowhere in particular.
    fn pick_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picking {
            return;
        }
        if !self.machine.is_empty() {
            match self.dirs.take() {
                Some(_) => cx.notify(),
                None => {
                    let path = self.path.value(cx).trim().to_string();
                    self.open_dir(path, window, cx);
                    let h = self.dirs_focus.clone();
                    window.defer(cx, move |window, cx| window.focus(&h, cx));
                }
            }
            return;
        }
        self.picking = true;
        cx.notify();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.await.ok().and_then(Result::ok).flatten();
            let _ = this.update_in(cx, |m, window, cx| {
                m.picking = false;
                if let Some(p) = picked.and_then(|v| v.into_iter().next()) {
                    let p = p.to_string_lossy().to_string();
                    if !p.is_empty() {
                        m.apply_repo_path(&p, window, cx);
                        m.effects(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `create`.
    pub fn create(&mut self, cx: &mut Context<Self>) {
        if !self.can_save(cx) {
            return;
        }
        self.saving = true;
        cx.notify();
        let path = self.path.value(cx).trim().to_string();
        let url = self.url.value(cx).trim().to_string();
        let name = self.name.value(cx).trim().to_string();
        let label = match (name.is_empty(), self.clone) {
            (false, _) => name,
            (true, false) => base_name(&path),
            (true, true) => base_name(url.trim_end_matches(".git")),
        };
        self.error.clear();
        let host = self.vcx.services.on(&self.place());
        let clone = self.clone.then(|| (url, path.clone()));
        let mut project = Project {
            // Names the machine it is added to.
            id: self.place(),
            name: label.clone(),
            repo_path: path,
            base_branch: self.base_branch.trim().to_string(),
            group_id: self.group_id.clone(),
            pic: project_pic_from_name(&label),
            ..Default::default()
        };
        let services = self.vcx.services.clone();
        let state = self.vcx.state.clone();
        cx.spawn(async move |this, cx| {
            let cloned = async {
                if let Some((url, parent)) = &clone {
                    let at = host?.projects.clone_repository(url, parent).await?;
                    project.repo_path = at;
                }
                Ok::<_, recur_services::Error>(())
            }
            .await;
            if let Err(e) = cloned {
                let _ = this.update(cx, |m, cx| {
                    m.error = e.message;
                    m.saving = false;
                    cx.notify();
                });
                return;
            }
            let saved = call(
                cx,
                services.projects.add_project(&project),
                "Could not create project",
            )
            .await;
            if let Some(saved) = saved {
                let load = state.update(cx, |s, cx| s.load_initial(cx));
                let _ = load.await;
                state.update(cx, |s, cx| {
                    toast(ToastKind::Success, "Project created", cx);
                    let resume = s.take_new_project_resume_new_task();
                    s.close_new_project(cx);
                    if resume && !saved.id.is_empty() {
                        s.open_new_task(&saved.id, None, cx);
                    }
                });
            }
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn stops(&self, cx: &App) -> Vec<Stop> {
        let mut v = Vec::new();
        if !self.vcx.state.read(cx).machines.is_empty() {
            v.push(Stop::Machine);
        }
        if !self.machine.is_empty() {
            v.push(Stop::Source);
        }
        if self.clone {
            v.push(Stop::Url);
        }
        v.extend([Stop::Path, Stop::Browse]);
        if self.dirs.is_some() {
            v.extend([Stop::Dirs, Stop::Hidden]);
        }
        v.push(Stop::Name);
        if !self.choices.is_empty() {
            v.push(Stop::Branch);
        }
        if self.has_groups(cx) {
            v.push(Stop::Group);
        }
        if self.can_save(cx) {
            v.push(Stop::Go);
        }
        v
    }

    /// This machine's groups; another's are not shown.
    fn has_groups(&self, cx: &App) -> bool {
        let groups = &self.vcx.state.read(cx).project_groups;
        self.machine.is_empty() && groups.iter().any(|g| machine_of(&g.id).is_none())
    }

    fn handle(&self, s: Stop, cx: &App) -> FocusHandle {
        match s {
            Stop::Machine => self.on.focus_handle(cx),
            Stop::Source => self.source_focus.clone(),
            Stop::Url => gpui_kit::Focusable::focus_handle(self.url.input.read(cx), cx),
            Stop::Dirs => self.dirs_focus.clone(),
            Stop::Hidden => self.hidden_focus.clone(),
            Stop::Path => gpui_kit::Focusable::focus_handle(self.path.input.read(cx), cx),
            Stop::Name => gpui_kit::Focusable::focus_handle(self.name.input.read(cx), cx),
            Stop::Browse => self.browse_focus.clone(),
            Stop::Branch => self.branch.focus_handle(cx),
            Stop::Group => self.group.focus_handle(cx),
            Stop::Go => self.go_focus.clone(),
        }
    }

    /// The window keydown listener (capture): Tab cycles, ⌘↵ creates, Escape closes unless a
    /// select menu is open.
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        let m = &ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();
        if key == "tab" && !m.platform && !m.control && !m.alt {
            cx.stop_propagation();
            let stops = self.stops(cx);
            let at = stops
                .iter()
                .position(|s| self.handle(*s, cx).is_focused(window));
            if let Some(i) = cycle(stops.len(), at, m.shift) {
                let s = stops[i];
                // `.kb-focus` rings only pickers and the submit button.
                self.kb = matches!(
                    s,
                    Stop::Machine
                        | Stop::Source
                        | Stop::Dirs
                        | Stop::Hidden
                        | Stop::Branch
                        | Stop::Group
                        | Stop::Go
                )
                .then_some(s);
                let h = self.handle(s, cx);
                window.focus(&h, cx);
                cx.notify();
            }
            return;
        }
        if self.dirs_focus.is_focused(window) && !m.modified() && self.dirs_key(key, window, cx) {
            cx.stop_propagation();
            return;
        }
        if self.source_focus.is_focused(window) && matches!(key, "left" | "right") {
            cx.stop_propagation();
            self.set_clone(key == "right", cx);
            return;
        }
        if key == "enter" && (m.platform || m.control) {
            cx.stop_propagation();
            self.create(cx);
            return;
        }
        if key == "escape" {
            let menus = [&self.on, &self.branch, &self.group];
            if menus.iter().any(|s| s.read(cx).is_open()) {
                return;
            }
            cx.stop_propagation();
            if self.dirs.take().is_some() {
                window.focus(&self.browse_focus, cx);
                cx.notify();
                return;
            }
            self.close(cx);
        }
    }
}

impl NewProjectModal {
    fn set_clone(&mut self, clone: bool, cx: &mut Context<Self>) {
        if self.clone != clone && !self.saving {
            self.clone = clone;
            self.error.clear();
            self.suggested_for.clear();
            self.effects(cx);
            cx.notify();
        }
    }

    /// Existing folder or Clone.
    fn source_row(&self, ring: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).tokens;
        let mut row = recur_ui::set::seg(cx)
            .id("np-source")
            .relative()
            .track_focus(&self.source_focus)
            .role(gpui_kit::accesskit::Role::RadioGroup)
            .aria_label("Where the project comes from")
            .when(ring, |d| d.child(outline(2., 2., 6., 0., t.amber)));
        for (clone, label) in [(false, "Existing folder"), (true, "Clone from a URL")] {
            let on = self.clone == clone;
            row = row.child(
                recur_ui::set::seg_btn(label, label, on, false, 11., cx)
                    .debug_selector(move || {
                        format!("np-source:{label}{}", if on { ":on" } else { "" })
                    })
                    .on_click(
                        cx.guarded_listener(move |m: &mut Self, _, _, cx| m.set_clone(clone, cx)),
                    ),
            );
        }
        div().flex().child(row).into_any_element()
    }

    /// The folders of the chosen machine, under the path field.
    fn dirs_list(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.dirs.as_ref()?;
        let t = Theme::of(cx).tokens;
        let row = |i: usize, name: String, glyph: IconName, cx: &mut Context<Self>| {
            let on = d.at == i;
            let sel = format!("np-dir:{name}");
            div()
                .id(("np-dir", i))
                .debug_selector(move || sel.clone())
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.))
                .h(px(26.))
                .px(px(10.))
                .cursor_pointer()
                .when(on, |d| d.bg(gpui_kit::Hsla::from(t.pane_2)))
                .hover(move |s| s.bg(gpui_kit::Hsla::from(t.pane_2)))
                .on_click(cx.guarded_listener(move |m: &mut Self, _, window, cx| {
                    if let Some(p) = m.dir_at(i) {
                        m.open_dir(p, window, cx);
                    }
                }))
                .child(icon(glyph).size(px(13.)).color(t.faint))
                .child(text(name).size(12.5).leading(1.3).color(t.text).truncate())
                .into_any_element()
        };
        let mut rows = Vec::new();
        if !d.list.parent.is_empty() {
            rows.push(row(0, "..".into(), IconName::Folder, cx));
        }
        for (i, e) in d.list.dirs.iter().enumerate() {
            let glyph = if e.repo {
                IconName::GitBranch
            } else {
                IconName::Folder
            };
            rows.push(row(i + 1, e.name.clone(), glyph, cx));
        }
        let note = if !d.error.is_empty() {
            Some((d.error.clone(), t.coral))
        } else if d.loading {
            Some(("Loading…".to_owned(), t.faint))
        } else if d.list.dirs.is_empty() {
            Some(("No folders here".to_owned(), t.faint))
        } else if d.list.truncated {
            Some(("There are more: type the path instead".to_owned(), t.faint))
        } else {
            None
        };
        let (dirs_ring, hidden_ring) = (
            self.kb == Some(Stop::Dirs) && self.dirs_focus.is_focused(window),
            self.kb == Some(Stop::Hidden) && self.hidden_focus.is_focused(window),
        );
        let hidden = self.hidden;
        Some(
            recur_ui::style::card(t.pane, t.line, 6.)
                .relative()
                .flex()
                .flex_col()
                .debug_selector(|| "np-dirs".into())
                .child(
                    div()
                        .id("np-dirs")
                        .track_focus(&self.dirs_focus)
                        .role(gpui_kit::accesskit::Role::ListBox)
                        .aria_label("Folders")
                        .max_h(px(190.))
                        .flex()
                        .flex_col()
                        .py(px(4.))
                        .overflow_y_scroll()
                        .track_scroll(&self.dirs_scroll)
                        .children(rows),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .px(px(10.))
                        .py(px(6.))
                        .border_t(px(1.))
                        .border_color(gpui_kit::Hsla::from(t.line_soft))
                        .child(div().flex_1().min_w_0().when_some(note, |d, (note, c)| {
                            d.child(text(note).size(11.5).leading(1.35).color(c))
                        }))
                        .child(text("Hidden folders").size(11.5).color(t.muted).nowrap())
                        .child(
                            recur_ui::set::tog(
                                "np-hidden",
                                "Show hidden folders",
                                hidden,
                                false,
                                cx,
                            )
                            .track_focus(&self.hidden_focus)
                            .when(hidden_ring, |d| d.child(outline(2., 2., 12., 1., t.amber)))
                            .on_click(cx.guarded_listener(
                                |m: &mut Self, _, window, cx| {
                                    m.hidden = !m.hidden;
                                    let at = m.dirs.as_ref().map(|d| d.list.path.clone());
                                    m.open_dir(at.unwrap_or_default(), window, cx);
                                },
                            )),
                        ),
                )
                .when(dirs_ring, |d| d.child(outline(2., 2., 6., 0., t.amber)))
                .into_any_element(),
        )
    }

    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        if !self.open {
            return div().into_any_element();
        }
        let t = Theme::of(cx).tokens;
        self.path.flush(window, cx);
        self.name.flush(window, cx);
        recur_ui::style::style_text_input(&self.path.input, cx);
        recur_ui::style::style_text_input(&self.name.input, cx);
        self.url.flush(window, cx);
        recur_ui::style::style_text_input(&self.url.input, cx);
        let state = self.vcx.state.read(cx);
        let has_machines = !state.machines.is_empty();
        let mut on_opts = vec![SelectOption::new("", "This machine")];
        on_opts.extend(state.machines.iter().map(|m| {
            let o = SelectOption::new(m.key.clone(), m.name.clone());
            if m.connected() { o } else { o.hint("offline") }
        }));
        if !state.machines.iter().any(|m| m.key == self.machine) {
            self.machine.clear();
        }
        let remote = !self.machine.is_empty();
        let key = self.machine.clone();
        self.on.update(cx, |s, cx| {
            s.set_options(on_opts, cx);
            if s.value() != &key {
                s.set_value(key, cx);
            }
            let mut ts = s.trigger().clone();
            ts.no_outline = true;
            if s.trigger() != &ts {
                s.set_trigger_style(ts, cx);
            }
        });
        let ring = |this: &Self, s: Stop, cx: &App| {
            this.kb == Some(s) && this.handle(s, cx).is_focused(window)
        };
        let on_ring = ring(self, Stop::Machine, cx);
        let source_ring = ring(self, Stop::Source, cx);
        let options: Vec<SelectOption> = self
            .choices
            .iter()
            .map(|b| SelectOption::new(b.name.clone(), b.name.clone()).group(b.group.clone()))
            .collect();
        let shown = if self.base_branch.is_empty() {
            options
                .first()
                .map(|o| o.value.to_string())
                .unwrap_or_default()
        } else {
            self.base_branch.clone()
        };
        let branch_ring =
            self.kb == Some(Stop::Branch) && self.branch.focus_handle(cx).is_focused(window);
        self.branch.update(cx, |s, cx| {
            if s.value() != &shown {
                s.set_value(shown.clone(), cx);
            }
            let mut ts = s.trigger().clone();
            ts.no_outline = true;
            if s.trigger() != &ts {
                s.set_trigger_style(ts, cx);
            }
            s.set_options(options.clone(), cx);
        });
        let groups = &self.vcx.state.read(cx).project_groups;
        let has_groups = self.has_groups(cx);
        let mut group_opts = vec![SelectOption::new("", "Ungrouped")];
        group_opts.extend(
            groups
                .iter()
                .filter(|g| machine_of(&g.id).is_none())
                .map(|g| SelectOption::new(g.id.clone(), g.name.clone())),
        );
        if !groups.iter().any(|g| g.id == self.group_id) {
            self.group_id.clear();
        }
        let gid = self.group_id.clone();
        let group_ring =
            self.kb == Some(Stop::Group) && self.group.focus_handle(cx).is_focused(window);
        self.group.update(cx, |s, cx| {
            s.set_options(group_opts, cx);
            if s.value() != &gid {
                s.set_value(gid, cx);
            }
            let mut ts = s.trigger().clone();
            ts.no_outline = true;
            if s.trigger() != &ts {
                s.set_trigger_style(ts, cx);
            }
        });

        let lbl = |s: &str| {
            text(s.to_string())
                .size(13.)
                .leading(1.45)
                .color(t.text)
                .nowrap()
        };
        let picking = self.picking;
        let browse = tbtn("np-browse", Tbtn::Default, TbtnSize::BASE, None, cx)
            .h_auto()
            .track_focus(&self.browse_focus)
            .debug_selector(|| "np-browse".into())
            .aria_label(if remote {
                "Browse folders on that machine"
            } else {
                "Browse for repository"
            })
            .when(!picking, |d| {
                d.on_click(cx.guarded_listener(|m, _, window, cx| m.pick_repo(window, cx)))
            })
            .child(icon(IconName::Folder).size(px(13.)))
            .child(button_label(
                if picking { "Opening…" } else { "Browse" },
                12.,
                weight::MEDIUM,
            ));
        let path_row = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .min_w_0()
            .child(lbl(if self.clone {
                "Into folder"
            } else {
                "Repository"
            }))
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
                            .debug_selector(|| "inp:Repository path".into())
                            .child(inp(
                                &self.path.input,
                                &"~/code/my-app".into(),
                                InpStyle::BASE,
                                window,
                                cx,
                            )),
                    )
                    .child(browse),
            )
            .children(self.dirs_list(window, cx));
        let name_row = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .min_w_0()
            .child(lbl("Name"))
            .child(
                div()
                    .flex()
                    .debug_selector(|| "inp:Project name".into())
                    .child(inp(
                        &self.name.input,
                        &"my-app".into(),
                        InpStyle::BASE,
                        window,
                        cx,
                    )),
            );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .pt(px(10.))
            .px(px(16.))
            .pb(px(4.))
            .when(has_machines, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .min_w_0()
                        .child(lbl("Machine"))
                        .child(
                            div()
                                .relative()
                                .child(self.on.clone())
                                .when(on_ring, |d| d.child(outline(2., 2., 6., 0., t.amber))),
                        ),
                )
            })
            .when(remote, |d| d.child(self.source_row(source_ring, cx)))
            .when(self.clone, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .min_w_0()
                        .child(lbl("Repository URL"))
                        .child(
                            div()
                                .flex()
                                .debug_selector(|| "inp:Repository URL".into())
                                .child(inp(
                                    &self.url.input,
                                    &"https://github.com/me/my-app".into(),
                                    InpStyle::BASE,
                                    window,
                                    cx,
                                )),
                        ),
                )
            })
            .child(path_row)
            .child(name_row);
        if !options.is_empty() {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .min_w_0()
                    .child(lbl("Default branch"))
                    .child(
                        div()
                            .relative()
                            .child(self.branch.clone())
                            .when(branch_ring, |d| d.child(outline(2., 2., 6., 0., t.amber))),
                    ),
            );
        }
        if has_groups {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .min_w_0()
                    .child(lbl("Group"))
                    .child(
                        div()
                            .relative()
                            .child(self.group.clone())
                            .when(group_ring, |d| d.child(outline(2., 2., 6., 0., t.amber))),
                    ),
            );
        }

        let can_save = self.can_save(cx);
        let saving = self.saving;
        let mut go = primary_button("np-go", (!can_save).then_some(t.pane), cx)
            .debug_selector(move || format!("np-go:{}", if can_save { "on" } else { "off" }))
            .relative()
            .track_focus(&self.go_focus);
        go = if saving {
            go.child(button_label(
                if self.clone {
                    "Cloning…"
                } else {
                    "Creating…"
                },
                13.,
                weight::SEMIBOLD,
            ))
        } else {
            go.child(button_label("Create project", 13., weight::SEMIBOLD))
                .child(recur_ui::kbd::kbd("⌘↵").size(12.).opacity(0.55))
        };
        if can_save {
            go = go.on_click(cx.guarded_listener(|m, _, _, cx| m.create(cx)));
        }
        if self.kb == Some(Stop::Go) && self.go_focus.is_focused(window) {
            go = go.child(outline(2., 2., 8., 0., t.amber));
        }
        let x = div()
            .id("np-x")
            .debug_selector(|| "np-x".into())
            .ml_auto()
            .flex_none()
            .cursor_pointer()
            .on_hover(cx.guarded_listener(|m, h: &bool, _, cx| {
                m.hover_x = *h;
                cx.notify();
            }))
            .on_click(cx.guarded_listener(|m, _, _, cx| m.close(cx)))
            .child(nt_esc_hint(self.hover_x, window, cx));
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pt(px(12.))
            .px(px(14.))
            .min_h(px(44.))
            .child(
                div().pt(px(2.)).px(px(2.)).child(
                    text("New project")
                        .size(14.)
                        .weight(weight::SEMIBOLD)
                        .leading(1.45)
                        .color(t.text),
                ),
            )
            .child(x);
        let foot = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .pt(px(10.))
            .px(px(14.))
            .pb(px(14.))
            .min_w_0()
            .child(go);
        let panel = modal_panel(cx)
            .w_full()
            .debug_selector(|| "np-modal".into())
            .child(head)
            .child(body)
            .when_some(
                self.offline(cx)
                    .or_else(|| Some(self.error.clone()).filter(|e| !e.is_empty())),
                |d, why| {
                    let sel = format!("np-error:{why}");
                    d.child(
                        div()
                            .debug_selector(move || sel.clone())
                            .px(px(16.))
                            .pt(px(10.))
                            .child(
                                text(why)
                                    .id("np-error")
                                    .size(12.)
                                    .leading(1.4)
                                    .color(t.coral),
                            ),
                    )
                },
            )
            .child(foot);
        let width = 440f32.min(f32::from(window.viewport_size().width) - 32.);
        let panel = with_shadow(panel, &MODAL_SHADOW, 16.)
            .id("np-modal")
            .w(px(width))
            .occlude()
            // `clearKeyboardFocus(modal)` on pointer down.
            .on_mouse_down(
                MouseButton::Left,
                cx.guarded_listener(|m, _, _, cx| {
                    m.kb = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            );
        modal_scrim(window, panel)
            .id("v-newproject")
            .debug_selector(|| "v-newproject".into())
            .track_focus(&self.focus)
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.guarded_listener(|m, _, _, cx| m.close(cx)),
            )
            .into_any_element()
    }
}

impl Render for NewProjectModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

/// The window's New project modal, for specs.
pub struct CurrentNewProject(pub gpui_kit::WeakEntity<NewProjectModal>);

impl gpui_kit::Global for CurrentNewProject {}

impl NewProjectModal {
    pub fn current(cx: &App) -> Option<Entity<NewProjectModal>> {
        cx.try_global::<CurrentNewProject>()
            .and_then(|c| c.0.upgrade())
    }

    /// The Name field.
    pub fn name(&self, cx: &App) -> String {
        self.name.value(cx)
    }
}

/// The overlay (`OverlaySlot::NewProject`).
pub fn build(vcx: &ViewContext, window: &mut Window, cx: &mut App) -> Entity<NewProjectModal> {
    let e = cx.new(|cx| NewProjectModal::new(vcx, window, cx));
    cx.set_global(CurrentNewProject(e.downgrade()));
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_after_the_last_path_segment() {
        assert_eq!(base_name("/Users/me/code/my-app/"), "my-app");
        assert_eq!(base_name("C:\\code\\app"), "app");
        assert_eq!(base_name("app"), "app");
        assert_eq!(base_name(""), "");
    }
}
