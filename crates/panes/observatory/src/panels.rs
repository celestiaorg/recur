//! The side docks and the main column's surfaces: which panel each side shows, the left
//! gutter and PR-detail agent dock, branch review versus editor, hiding the center, focus
//! zones and the ⌘1 / ⌘2 / ⌘3 workbench focus, the terminal maximize overlay, findings, and
//! the editor's native full screen.

use gpui_kit::FocusHandle;
use recur_ui::guard::Guarded;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::{App, AppContext as _, Context, Entity, Task, Window};
use recur_domain::Finding;
use recur_ui::widgets::ToastKind;
use recur_view_core::prefs::{CodePanelKey, PanelSide, TerminalPlacement};
use recur_view_core::{call_read, toast};
use recur_view_review::files_changed::CommitFoot;
use recur_view_review::review_diff::{ReviewTab, write_review_tab};
use recur_view_review::surface::{ReviewSurface, SurfaceEvent, SurfaceProps};

use crate::model::{FocusZone, MainSurface, Pane};
use crate::obs::{
    Observatory, ObservatoryEvent, OpenRequest, OverlayRect, TERM_MAX_MS, TermMaxPhase,
};

impl Observatory {
    // ---- docks ----

    pub(crate) fn set_left_gutter_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.props.left_open.is_some() {
            cx.emit(ObservatoryEvent::ToggleLeft(open));
        } else {
            self.local_left_open = open;
        }
        self.persist_editor_session(cx);
        cx.notify();
    }

    pub(crate) fn set_show_side(&mut self, open: bool, cx: &mut Context<Self>) {
        self.show_side = open;
        self.persist_editor_session(cx);
        cx.notify();
    }

    /// The portaled PR dock's hide toggle, for PR detail's focus restore.
    pub fn pr_dock_toggle_focus(&self) -> Option<FocusHandle> {
        Some(self.pr_toggle_focus.clone())
    }

    /// The PR-detail agent dock, when that is the visible chat.
    pub(crate) fn set_pr_agent_dock_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.pr_agent_dock_open = open;
            cx.notify();
        });
        if !open {
            cx.emit(ObservatoryEvent::PrDetailFocus(false));
        }
    }

    /// ⌥⌘B.
    pub(crate) fn toggle_visible_left_panel(&mut self, cx: &mut Context<Self>) {
        if self.portal_agent_to_pr(cx) {
            let open = self.state.read(cx).pr_agent_dock_open;
            self.set_pr_agent_dock_open(!open, cx);
        } else if self.has_left(cx) {
            let open = self.left_gutter_open();
            if open {
                self.show_center(cx);
            }
            self.set_left_gutter_open(!open, cx);
        }
    }

    /// Brings a hidden center back on the view it had.
    pub(crate) fn show_center(&mut self, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        self.state.update(cx, |s, cx| {
            if s.center_hidden(&id) {
                s.set_center_hidden(&id, false, cx);
            }
        });
    }

    /// Hides the center column: the left column (shown if it was hidden) takes its width, and
    /// keys in the center go to the chat.
    fn hide_center(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() || self.props.main_blocked || !self.has_left(cx) {
            return;
        }
        let in_center = self.tabs_focus.contains_focused(window, cx)
            || (self.main_focus.contains_focused(window, cx)
                && (self.term_is_center(cx) || !self.in_dock(window, cx)));
        self.review_unhid_for.clear();
        self.set_editor_fullscreen(false, window, cx);
        self.set_left_gutter_open(true, cx);
        self.state
            .update(cx, |s, cx| s.set_center_hidden(&id, true, cx));
        if !in_center {
            return;
        }
        if self
            .panels_on(PanelSide::Left, cx)
            .contains(&CodePanelKey::Maestro)
        {
            self.focus_agent_panel(window, cx).detach();
        } else {
            window.focus(&self.left_focus, cx);
        }
    }

    /// The toolbar's center toggle.
    pub(crate) fn toggle_center(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.center_hidden(cx) {
            self.show_center(cx);
        } else {
            self.hide_center(window, cx);
        }
    }

    /// Keep the active panel valid when Settings moves panels between sides.
    pub(crate) fn keep_panel_kinds_valid(&mut self, cx: &mut Context<Self>) {
        let left = self.panels_on(PanelSide::Left, cx);
        let right = self.panels_on(PanelSide::Right, cx);
        if !left.is_empty() && !left.contains(&self.left_kind) {
            self.left_kind = left[0];
        }
        if !right.is_empty() && !right.contains(&self.right_kind) {
            self.right_kind = right[0];
        }
    }

    /// The branch review, once it has been shown.
    pub fn review_surface(
        &self,
    ) -> Option<&gpui_kit::Entity<recur_view_review::surface::ReviewSurface>> {
        self.review_surface.as_ref()
    }

    /// Show the review's uncommitted work with its file list and the commit message box
    /// focused under it; whether it took focus (nothing to commit leaves it unfocused).
    pub fn focus_commit_msg(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.open_working_review(window, cx);
        if self.review_strip_tab(cx) != ReviewTab::Uncommitted {
            return false;
        }
        if let Some(r) = &self.review_surface {
            let files = r.read(cx).files_view().clone();
            if !files.read(cx).sidebar_open() {
                files.update(cx, |f, cx| f.set_sidebar_open(true, cx));
            }
        }
        self.inputs.focus_commit_msg(window, cx)
    }

    /// Whether the commit message box has the keys.
    pub fn commit_msg_focused(&self, window: &Window, cx: &App) -> bool {
        gpui_kit::Focusable::focus_handle(self.inputs.commit.read(cx), cx).is_focused(window)
    }

    /// The review tab that shows.
    pub fn shown_review_tab(&self, cx: &App) -> ReviewTab {
        self.review_strip_tab(cx)
    }

    /// `selectCodePanel`: show a panel on its side (and load / focus what it needs).
    pub fn select_code_panel(
        &mut self,
        next: CodePanelKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let side = self.panel_side(next, cx);
        if self.props.main_blocked && side != PanelSide::Left {
            return;
        }
        if side == PanelSide::Left {
            self.left_kind = next;
            self.set_left_gutter_open(true, cx);
        } else {
            self.right_kind = next;
            self.set_show_side(true, cx);
        }
        if next == CodePanelKey::Findings {
            self.load_findings(cx).detach();
        }
        if next == CodePanelKey::Search {
            let input = self.inputs.query.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |s, cx| {
                    s.focus(window, cx);
                    s.select_all(window, cx);
                });
            });
        }
        cx.notify();
    }

    /// `paneBadgeCount`.
    pub(crate) fn pane_badge_count(&self, key: CodePanelKey, cx: &App) -> usize {
        match key {
            CodePanelKey::Maestro => self.unseen_chat_count(cx),
            CodePanelKey::Findings => self.open_findings_count(),
            CodePanelKey::Artifacts => self.unseen_artifact_count(cx),
            CodePanelKey::Problems => self.problem_counts(cx).total,
            _ => 0,
        }
    }

    /// The Plan button's title, with the plan's remaining steps.
    pub(crate) fn plan_badge_title(&self, cx: &App) -> String {
        match self.plan_open_count(cx) {
            0 => "Plan".into(),
            n => format!("Plan ({n} remaining)"),
        }
    }

    /// `paneBadgeTitle`.
    pub(crate) fn pane_badge_title(&self, key: CodePanelKey, cx: &App) -> String {
        let (_, title) = self.panel_label(key);
        let n = self.pane_badge_count(key, cx);
        if n == 0 {
            return title;
        }
        match key {
            CodePanelKey::Maestro => format!("{title} ({n} unread)"),
            CodePanelKey::Findings => format!("{title} ({n} open)"),
            CodePanelKey::Artifacts => format!("{title} ({n} new)"),
            CodePanelKey::Problems => {
                let c = self.problem_counts(cx);
                format!("{title} ({}E {}W)", c.errors, c.warnings)
            }
            _ => title,
        }
    }

    /// The workspace's LSP problems (`problemsList`).
    pub(crate) fn problems(&self, cx: &App) -> Vec<crate::lsp::problems::LspProblem> {
        let all = crate::lsp::problems::peek_problems(cx);
        crate::lsp::problems::problems_for_workspace(&all, &self.props.workspace_id)
    }

    pub(crate) fn problem_counts(&self, cx: &App) -> crate::lsp::problems::ProblemCounts {
        crate::lsp::problems::count_problems(&self.problems(cx))
    }

    // ---- branch review ----

    /// `setMainSurface`: a view only while it has something to show
    /// ([`Self::surface_available`]); persisted with the session.
    pub(crate) fn set_main_surface(&mut self, next: MainSurface, cx: &mut Context<Self>) {
        let pref = if self.surface_available(next, cx) {
            next
        } else {
            MainSurface::Editor
        };
        if Some(pref) == self.main_surface_pref {
            return;
        }
        self.main_surface_pref = Some(pref);
        self.persist_or_clear_editor_session(cx);
        cx.notify();
    }

    fn close_review_surface(&mut self, cx: &mut Context<Self>) {
        let restore = std::mem::take(&mut self.review_unhid_for);
        self.set_main_surface(MainSurface::Editor, cx);
        if !restore.is_empty() {
            self.state
                .update(cx, |s, cx| s.set_terminal_dock_open(&restore, true, cx));
        }
    }

    /// `toggleReview` (⌥⌘R, the toolbar button).
    pub(crate) fn toggle_review(&mut self, cx: &mut Context<Self>) {
        self.toggle_surface(MainSurface::Review, cx);
    }

    fn toggle_surface(&mut self, surface: MainSurface, cx: &mut Context<Self>) {
        if self.props.main_blocked {
            return;
        }
        if self.surface_showing(surface, cx) {
            self.close_review_surface(cx);
        } else {
            self.show_surface(surface, cx);
        }
    }

    /// Switches the main column to a view other than the editor (the review, the pull
    /// request, the plan); nothing when it shows. The terminal in place
    /// of the editor covers them too, so it gives way (closing the review brings it back), and a
    /// hidden center shows.
    pub fn show_surface(&mut self, surface: MainSurface, cx: &mut Context<Self>) {
        let covered = self.term_is_center(cx);
        if self.props.main_blocked {
            return;
        }
        if self.surface_showing(surface, cx) {
            return;
        }
        let from_editor = self.main_surface(cx) == MainSurface::Editor;
        let opening_review = surface == MainSurface::Review && self.main_surface(cx) != surface;
        self.set_main_surface(surface, cx);
        if from_editor || covered {
            self.review_unhid_for.clear();
            if covered {
                self.review_unhid_for = self.props.workspace_id.clone();
            }
        }
        self.show_editor_place(cx);
        if opening_review && self.working_dirty_count() > 0 {
            self.set_review_tab(ReviewTab::Uncommitted, cx);
        }
    }

    /// `showReviewSurface`.
    pub(crate) fn show_review_surface(&mut self, cx: &mut Context<Self>) {
        if self.is_git(cx) {
            self.show_surface(MainSurface::Review, cx);
        }
    }

    /// The toolbar's pull request button.
    pub(crate) fn show_pr_surface(&mut self, cx: &mut Context<Self>) {
        self.show_surface(MainSurface::Pr, cx);
    }

    /// `openWorkingReview`: the review on its Uncommitted tab (Changes with a clean tree).
    pub(crate) fn open_working_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.props.main_blocked || !self.is_git(cx) {
            return;
        }
        self.show_review_surface(cx);
        if self.working_dirty_count() > 0 {
            self.set_review_tab(ReviewTab::Uncommitted, cx);
        }
        self.sync_review_surface(window, cx);
    }

    /// `openTurnReview`: a chat turn's checkpoint diff as a commit scope.
    pub fn open_turn_review(
        &mut self,
        c: recur_domain::Commit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.props.main_blocked || !self.is_git(cx) {
            return;
        }
        self.show_review_surface(cx);
        self.set_review_tab(ReviewTab::Commits, cx);
        self.sync_review_surface(window, cx);
        if let Some(r) = self.review_surface.clone() {
            r.update(cx, |r, cx| r.open_commit(c, window, cx));
        }
    }

    /// Keyboard ⌥⌘R parks focus on the surface it opened (or back on the editor).
    pub(crate) fn park_after_review_toggle(
        &mut self,
        opening: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = self.root_token;
        cx.defer_in(window, move |o, window, cx| {
            if o.root_token != token {
                return;
            }
            o.sync_editors(window, cx);
            o.sync_review_surface(window, cx);
            if opening {
                if let Some(r) = o.review_surface.clone() {
                    let _ = r;
                    window.focus(&o.review_focus, cx);
                    return;
                }
                window.focus(&o.main_focus, cx);
                return;
            }
            let want_split = o.split_open && o.focused_pane == Pane::Split && !o.show_diff();
            let target = if want_split {
                o.split_editor.clone()
            } else if o.show_diff() {
                o.merge_editor.as_ref().map(|(_, e)| e.clone())
            } else {
                o.main_editor.clone()
            };
            match target {
                Some(e) => e.update(cx, |e, cx| e.focus(window, cx)),
                None => window.focus(&o.main_focus, cx),
            }
        });
    }

    /// Show the review's `next` tab.
    pub fn set_review_tab(&mut self, next: ReviewTab, cx: &mut Context<Self>) {
        if next != ReviewTab::Commits
            && let Some(r) = self.review_surface.clone()
            && let Some(w) = self.window
        {
            let _ = w.update(cx, |_, window, cx| {
                r.update(cx, |r, cx| r.clear_commit_scope(window, cx))
            });
        }
        self.review_tab = next;
        self.state
            .update(cx, |s, _| write_review_tab(s.storage_mut(), next));
        cx.notify();
    }

    /// The last uncommitted change went (committed, discarded): the review leaves its
    /// Uncommitted tab for Changes, and stays there when new edits come in.
    pub(crate) fn leave_uncommitted_when_clean(&mut self, cx: &mut Context<Self>) {
        if self.working_status.is_empty() && self.review_tab == ReviewTab::Uncommitted {
            self.set_review_tab(ReviewTab::Changes, cx);
        }
    }

    pub(crate) fn cycle_review_tab(&mut self, dir: i32, cx: &mut Context<Self>) {
        if !self.review_has_commits(cx) {
            return;
        }
        let all = [
            ReviewTab::Uncommitted,
            ReviewTab::Changes,
            ReviewTab::Commits,
        ];
        let skip = usize::from(self.working_dirty_count() == 0);
        let tabs = &all[skip..];
        let i = tabs
            .iter()
            .position(|t| *t == self.review_strip_tab(cx))
            .unwrap_or(0) as i32;
        let next = tabs[((i + dir).rem_euclid(tabs.len() as i32)) as usize];
        self.set_review_tab(next, cx);
    }

    /// `showEditorSurface`.
    pub(crate) fn show_editor_surface(&mut self, cx: &mut Context<Self>) {
        self.review_unhid_for.clear();
        self.set_main_surface(MainSurface::Editor, cx);
        self.show_editor_place(cx);
    }

    /// Makes room for the center's view: a hidden center shows, and the terminal in place of
    /// the editor gives way.
    pub(crate) fn show_editor_place(&mut self, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if self.state.read(cx).editor_hidden(&id) {
            self.state.update(cx, |s, cx| s.show_editor(&id, cx));
        }
    }

    /// A command about to work in the editor: a hidden center shows it.
    pub(crate) fn show_hidden_editor(&mut self, cx: &mut Context<Self>) {
        if self.center_hidden(cx) {
            self.show_editor_surface(cx);
        }
    }

    /// ⌥⌘E: to the editor; on it, hides the center (in place of the editor, the terminal takes
    /// it).
    pub(crate) fn toggle_editor_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() || self.props.main_blocked {
            return;
        }
        self.review_unhid_for.clear();
        if !self.surface_showing(MainSurface::Editor, cx) {
            self.show_editor_surface(cx);
        } else if self.term_placement(cx) == TerminalPlacement::Center {
            self.state
                .update(cx, |s, cx| s.set_terminal_dock_open(&id, true, cx));
        } else {
            self.hide_center(window, cx);
        }
    }

    /// The toolbar's placement menu: this workspace's own placement, or back to the default.
    pub(crate) fn pick_term_placement(&mut self, key: &str, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() || self.props.main_blocked || self.term_overlaying() {
            return;
        }
        self.review_unhid_for.clear();
        let p = TerminalPlacement::parse(key);
        self.state
            .update(cx, |s, cx| s.set_terminal_placement(&id, p, cx));
    }

    /// The commit composer, made on first use: the review's Uncommitted tab or the explorer
    /// draws it.
    pub(crate) fn commit_foot_part(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<recur_ui::isolated::Part<Self>> {
        if let Some(f) = &self.commit_foot {
            return f.clone();
        }
        let f = recur_ui::isolated::Part::of(cx, Self::render_commit_foot);
        self.inputs.commit_view.redraws(f.entity_id());
        self.commit_foot = Some(f.clone());
        f
    }

    /// The `ReviewSurface` props (`<ReviewSurface …>`), mounted for git roots.
    /// [`ReviewSig`] holds them comparably, so an unchanged frame skips the push.
    pub(crate) fn sync_review_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_git(cx) {
            self.review_surface = None;
            return;
        }
        let excludes = crate::explorer::explorer_exclude(self.state.read(cx).storage());
        let findings = self.review_findings_by_path(cx);
        let mut dirty: Vec<String> = self.working_status.keys().cloned().collect();
        dirty.sort();
        let mut conflicted: Vec<String> = self
            .working_status
            .iter()
            .filter(|(_, st)| st.as_str() == "!")
            .map(|(p, _)| p.clone())
            .collect();
        conflicted.sort();
        let mut staged = self.staged_files.clone();
        staged.sort();
        let mut unstaged = self.unstaged_files.clone();
        unstaged.sort();
        let tab = self.review_strip_tab(cx);
        let active = self.main_surface(cx) == MainSurface::Review && !self.center_hidden(cx);
        if !(active && tab == ReviewTab::Uncommitted) && !self.cards.is_empty() {
            cx.defer_in(window, |o, _, cx| o.release_cards(cx));
        }
        let sig = ReviewSig {
            project_id: self.props.project_id.clone(),
            workspace_id: self.props.workspace_id.clone(),
            base_label: self.review_base(cx),
            refresh: self.review_refresh,
            active,
            tab,
            count: self.review_paths(cx).len(),
            excludes,
            findings,
            dirty,
            conflicted,
            staged,
            unstaged,
            restore: self.review_restore.clone(),
        };
        if self.review_surface.is_some() && self.review_sig.as_ref() == Some(&sig) {
            return;
        }
        self.review_sig = Some(sig.clone());
        let foot = self.commit_foot_part(cx);
        let props = SurfaceProps {
            project_id: sig.project_id,
            workspace_id: sig.workspace_id,
            base_label: sig.base_label,
            refresh: sig.refresh,
            active: sig.active,
            chosen: self.main_surface_pref.is_some(),
            tab: sig.tab,
            count: sig.count,
            exclude_matchers: Some(Rc::new(recur_code::glob::compile_excludes(&sig.excludes))),
            findings_by_path: Some(Rc::new(sig.findings)),
            dirty_paths: Some(Rc::new(sig.dirty.into_iter().collect())),
            restore: sig.restore,
            working_index: Some(Rc::new(self.working_index())),
            commit_foot: Some(CommitFoot {
                view: foot.into(),
                fit: self.commit_fit.clone(),
                focus: gpui_kit::Focusable::focus_handle(self.inputs.commit.read(cx), cx),
            }),
            working_editors: Some(self.card_host()),
        };
        match self.review_surface.clone() {
            Some(r) => r.update(cx, |r, cx| r.set_props(props, window, cx)),
            None => {
                let state = self.state.clone();
                let r = cx.new(|cx| ReviewSurface::new(state, props, window, cx));
                let weak = self.weak.clone();
                // The review host is cached: line notes' text boxes mount here, above it.
                let files = r.read(cx).files_view().clone();
                files.update(cx, |f, _| f.mount_note_portals_above());
                r.update(cx, |r, cx| {
                    let add: recur_view_review::diff_file::AddFindingFn =
                        Rc::new(move |path, line, body, end, _window, cx: &mut App| {
                            match weak.upgrade() {
                                Some(o) => o.update(cx, |o, cx| {
                                    o.add_review_finding(path, line, body, end, cx)
                                }),
                                None => Task::ready(false),
                            }
                        });
                    r.set_add_finding(Some(add), window, cx);
                });
                let sub =
                    cx.guarded_subscribe_in(&r, window, |o, _, ev: &SurfaceEvent, window, cx| {
                        match ev {
                            SurfaceEvent::TabChange(t) => o.set_review_tab(*t, cx),
                            SurfaceEvent::OpenFile(path, line) => {
                                o.open_path(
                                    OpenRequest::new(path.clone())
                                        .line(line.unwrap_or(0).max(0) as usize)
                                        .prefer_diff(true),
                                    window,
                                    cx,
                                )
                                .detach();
                            }
                            SurfaceEvent::OpenFinding(f) => o.open_review_finding(f, window, cx),
                            SurfaceEvent::ShowFindings => {
                                o.select_code_panel(CodePanelKey::Findings, window, cx)
                            }
                            SurfaceEvent::Bound(b) => {
                                if o.review_bound != *b {
                                    o.review_bound = b.clone();
                                    cx.notify();
                                }
                            }
                            SurfaceEvent::Stage(paths, on) => o.stage_paths(paths.clone(), *on, cx),
                            SurfaceEvent::Discard(paths, label) => {
                                o.discard_paths(paths.clone(), label, window, cx)
                            }
                            SurfaceEvent::DiscardAll => o.discard_all_working(window, cx),
                        }
                    });
                // The explorer pins the composer while the review's file list is hidden.
                let mut list_open = files.read(cx).sidebar_open();
                let list = cx.guarded_observe(&files, move |_, f, cx| {
                    let open = f.read(cx).sidebar_open();
                    if open != list_open {
                        list_open = open;
                        cx.notify();
                    }
                });
                self.review_subs = vec![sub, list];
                self.review_surface = Some(r);
            }
        }
    }

    /// Bump the review stack's refresh after git status moves.
    pub(crate) fn sync_review_props_later(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// A line-comment composer is open in review (live refresh holds the stack still).
    pub(crate) fn review_composer_open(&self, cx: &App) -> bool {
        self.review_surface
            .as_ref()
            .is_some_and(|r| r.read(cx).composer_open(cx))
    }

    /// `reviewFindingsByPath`: open findings grouped by rel path.
    pub(crate) fn review_findings_by_path(
        &self,
        cx: &App,
    ) -> recur_view_review::findings::FindingsByPath {
        let mut out: recur_view_review::findings::FindingsByPath = Vec::new();
        for f in &self.findings {
            if !(f.status.is_empty() || f.status == "open") || f.file.is_empty() {
                continue;
            }
            let p = self.finding_rel_path(&f.file, cx);
            if p.is_empty() || p.starts_with('/') {
                continue;
            }
            match out.iter_mut().find(|(k, _)| *k == p) {
                Some((_, list)) => list.push(f.clone()),
                None => out.push((p, vec![f.clone()])),
            }
        }
        out
    }

    /// `openFindingsByPath`: explorer flags (count and worst severity).
    pub(crate) fn open_findings_by_path(
        &self,
        cx: &App,
    ) -> std::collections::HashMap<String, recur_view_review::findings::FindingFlag> {
        let mut map: std::collections::HashMap<String, recur_view_review::findings::FindingFlag> =
            std::collections::HashMap::new();
        for f in &self.findings {
            if !(f.status.is_empty() || f.status == "open") || f.file.is_empty() {
                continue;
            }
            let p = self.finding_rel_path(&f.file, cx);
            if p.is_empty() || p.starts_with('/') {
                continue;
            }
            let sev = f.severity.to_string();
            let sev = if sev.is_empty() {
                "info".to_string()
            } else {
                sev
            };
            match map.get_mut(&p) {
                None => {
                    map.insert(
                        p,
                        recur_view_review::findings::FindingFlag {
                            count: 1,
                            severity: sev,
                        },
                    );
                }
                Some(cur) => {
                    cur.count += 1;
                    if recur_view_review::findings::severity_rank(&sev)
                        > recur_view_review::findings::severity_rank(&cur.severity)
                    {
                        cur.severity = sev;
                    }
                }
            }
        }
        map
    }

    fn open_review_finding(&mut self, f: &Finding, window: &mut Window, cx: &mut Context<Self>) {
        if f.id.is_empty() {
            return;
        }
        let id = f.id.clone();
        self.findings_panel
            .update(cx, |p, cx| p.expand(vec![id], None, cx));
        self.select_code_panel(CodePanelKey::Findings, window, cx);
    }

    // ---- findings ----

    /// `loadFindings`.
    pub(crate) fn load_findings(&mut self, cx: &mut Context<Self>) -> Task<Vec<Finding>> {
        let id = self.props.workspace_id.clone();
        if id.is_empty() {
            self.findings.clear();
            return Task::ready(Vec::new());
        }
        let svc = self.services.clone();
        cx.spawn(async move |this, cx| {
            let f = call_read(cx, svc.observatory.list_findings(&id), "Findings failed").await;
            this.update(cx, |o, cx| {
                if let Some(f) = f
                    && o.props.workspace_id == id
                {
                    o.findings = f;
                    cx.notify();
                }
                o.findings.clone()
            })
            .unwrap_or_default()
        })
    }

    /// `addReviewFinding`: a review line note becomes an open finding.
    pub(crate) fn add_review_finding(
        &mut self,
        path: String,
        line: i64,
        body: String,
        end_line: i64,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let id = self.props.workspace_id.clone();
        let trimmed = body.trim().to_string();
        if id.is_empty() || trimmed.is_empty() || path.trim().is_empty() {
            return Task::ready(false);
        }
        let svc = self.services.clone();
        cx.spawn(async move |this, cx| {
            match svc
                .observatory
                .create_finding(&id, &path, line, &trimmed, end_line)
                .await
            {
                Ok(_) => {
                    let _ = this.update(cx, |o, cx| o.load_findings(cx).detach());
                    true
                }
                Err(err) => {
                    cx.update(|cx| {
                        let m = err.message.clone();
                        toast(
                            ToastKind::Error,
                            if m.is_empty() {
                                "Could not save finding".into()
                            } else {
                                m
                            },
                            cx,
                        )
                    });
                    false
                }
            }
        })
    }

    /// `setFindingStatus`: optimistic, rolled back on failure.
    pub(crate) fn set_finding_status(&mut self, f: &Finding, status: &str, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() || !self.finding_busy_id.is_empty() {
            return;
        }
        let prev = f.status.clone();
        let fid = f.id.clone();
        self.finding_busy_id = fid.clone();
        for x in &mut self.findings {
            if x.id == fid {
                x.status = status.to_string();
            }
        }
        cx.notify();
        let svc = self.services.clone();
        let status = status.to_string();
        cx.spawn(async move |this, cx| {
            let res = svc.observatory.set_finding_status(&id, &fid, &status).await;
            let _ = this.update(cx, |o, cx| {
                match res {
                    Ok(updated) => {
                        for x in &mut o.findings {
                            if x.id == fid {
                                *x = updated.clone();
                            }
                        }
                    }
                    Err(err) => {
                        for x in &mut o.findings {
                            if x.id == fid {
                                x.status = prev.clone();
                            }
                        }
                        let m = err.message.clone();
                        toast(
                            ToastKind::Error,
                            if m.is_empty() {
                                "Could not update finding".into()
                            } else {
                                m
                            },
                            cx,
                        );
                    }
                }
                o.finding_busy_id.clear();
                cx.notify();
            });
        })
        .detach();
    }

    /// `addFindingNote`: a pending note shows at once.
    pub(crate) fn add_finding_note(&mut self, f: &Finding, body: &str, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        let trimmed = body.trim().to_string();
        if id.is_empty() || !self.finding_busy_id.is_empty() || trimmed.is_empty() {
            return;
        }
        let fid = f.id.clone();
        self.finding_busy_id = fid.clone();
        let prev_notes = f.notes.clone();
        for x in &mut self.findings {
            if x.id == fid {
                x.notes.push(recur_domain::FindingNote {
                    id: "pending".into(),
                    author: "human".into(),
                    body: trimmed.clone(),
                    created_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                });
            }
        }
        cx.notify();
        let svc = self.services.clone();
        cx.spawn(async move |this, cx| {
            let res = svc.observatory.add_finding_note(&id, &fid, &trimmed).await;
            let _ = this.update(cx, |o, cx| {
                o.apply_finding_result(&fid, res, prev_notes, "Could not add note", cx);
            });
        })
        .detach();
    }

    /// `deleteFindingNote`.
    pub(crate) fn delete_finding_note(
        &mut self,
        f: &Finding,
        note_id: &str,
        cx: &mut Context<Self>,
    ) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() || !self.finding_busy_id.is_empty() || note_id.is_empty() {
            return;
        }
        let fid = f.id.clone();
        self.finding_busy_id = fid.clone();
        let prev_notes = f.notes.clone();
        for x in &mut self.findings {
            if x.id == fid {
                x.notes.retain(|n| n.id != note_id);
            }
        }
        cx.notify();
        let svc = self.services.clone();
        let note_id = note_id.to_string();
        cx.spawn(async move |this, cx| {
            let res = svc
                .observatory
                .delete_finding_note(&id, &fid, &note_id)
                .await;
            let _ = this.update(cx, |o, cx| {
                o.apply_finding_result(&fid, res, prev_notes, "Could not delete note", cx);
            });
        })
        .detach();
    }

    fn apply_finding_result(
        &mut self,
        fid: &str,
        res: recur_services::Result<Finding>,
        prev_notes: Vec<recur_domain::FindingNote>,
        fail: &str,
        cx: &mut Context<Self>,
    ) {
        match res {
            Ok(updated) => {
                for x in &mut self.findings {
                    if x.id == fid {
                        *x = updated.clone();
                    }
                }
            }
            Err(err) => {
                for x in &mut self.findings {
                    if x.id == fid {
                        x.notes = prev_notes.clone();
                    }
                }
                let m = err.message.clone();
                toast(
                    ToastKind::Error,
                    if m.is_empty() { fail.to_string() } else { m },
                    cx,
                );
            }
        }
        self.finding_busy_id.clear();
        cx.notify();
    }

    // ---- focus ----

    /// `onObsFocusIn`: map the focused region to the tab-underline zone.
    /// Recompute the zone whenever focus enters or leaves `h` inside the Observatory
    /// (GPUI only reports entering a handle's subtree).
    pub(crate) fn watch_zone(
        &self,
        h: &gpui_kit::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [gpui_kit::Subscription; 2] {
        [
            cx.on_focus_in(h, window, |o, window, cx| o.on_obs_focus_in(window, cx)),
            cx.on_focus_out(h, window, |o, _, window, cx| {
                if o.focus.contains_focused(window, cx) {
                    o.on_obs_focus_in(window, cx);
                }
            }),
        ]
    }

    pub(crate) fn on_obs_focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Quick Open and the command prompts mount outside `.obs` in the page.
        if self.quick_open.read(cx).contains_focus(window, cx) || self.prompts_reply.is_some() {
            return;
        }
        let zone = if self
            .dock
            .as_ref()
            .is_some_and(|(_, d)| d.read(cx).contains_focus(window, cx))
        {
            FocusZone::Terminal
        } else if self.files_focus.contains_focused(window, cx) {
            FocusZone::Editor
        } else if self.left_focus.contains_focused(window, cx) {
            FocusZone::Agent
        } else if self.main_focus.contains_focused(window, cx)
            || self.tabs_focus.contains_focused(window, cx)
        {
            FocusZone::Editor
        } else {
            FocusZone::Other
        };
        if zone != self.focus_zone {
            self.focus_zone = zone;
            self.sync_side_effects(cx);
            // Focus listeners run inside the draw, where a notify does not schedule a frame.
            cx.defer_in(window, |_, _, cx| cx.notify());
        }
    }

    pub(crate) fn clear_term_max(&mut self, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        if !id.is_empty() {
            self.state
                .update(cx, |s, cx| s.set_terminal_dock_maximized(&id, false, cx));
        }
    }

    /// `focusAgentComposer`: keys into the visible agent composer (the host's chat).
    pub(crate) fn focus_agent_composer(&mut self, token: u64, cx: &mut Context<Self>) {
        if self.root_token != token {
            return;
        }
        cx.emit(ObservatoryEvent::FocusAgentComposer);
    }

    /// `showAgentPanel`: bring the transcript on screen without taking focus.
    pub fn show_agent_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_term_max(cx);
        if self.portal_agent_to_pr(cx) {
            self.set_pr_agent_dock_open(true, cx);
            return;
        }
        self.select_code_panel(CodePanelKey::Maestro, window, cx);
    }

    /// ⌘1 `focusAgentPanel`.
    pub(crate) fn focus_agent_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let token = self.root_token;
        if self.portal_agent_to_pr(cx) {
            self.clear_term_max(cx);
            self.set_pr_agent_dock_open(true, cx);
        } else if !self.has_left(cx)
            || !self
                .panels_on(PanelSide::Left, cx)
                .contains(&CodePanelKey::Maestro)
        {
            return Task::ready(());
        } else {
            self.clear_term_max(cx);
            self.left_kind = CodePanelKey::Maestro;
            self.set_left_gutter_open(true, cx);
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(0))
                .await;
            let _ = this.update(cx, |o, cx| o.focus_agent_composer(token, cx));
        })
    }

    /// ⌘2 `focusCodePanel`: a hidden center shows first, and takes the keys once it is laid out.
    pub(crate) fn focus_code_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.root_token;
        self.clear_term_max(cx);
        if self.center_hidden(cx) {
            self.show_center(cx);
            cx.on_next_frame(window, move |_, window, cx| {
                cx.on_next_frame(window, move |o, window, cx| {
                    if o.root_token == token {
                        o.focus_code_panel(window, cx);
                    }
                });
            });
            return;
        }
        let pane = if self.split_open && self.focused_pane == Pane::Split {
            Pane::Split
        } else {
            Pane::Main
        };
        self.focus_pane(pane, window, cx);
        cx.defer_in(window, move |o, window, cx| {
            if o.root_token != token {
                return;
            }
            let in_main = o.main_focus.contains_focused(window, cx)
                && !o
                    .dock
                    .as_ref()
                    .is_some_and(|(_, d)| d.read(cx).contains_focus(window, cx));
            if in_main {
                return;
            }
            o.focus_zone = FocusZone::Editor;
            window.focus(&o.main_focus, cx);
            cx.notify();
        });
    }

    /// Opens the terminal dock on session `id`'s tab with keys in it.
    pub fn focus_terminal(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.root_token;
        self.focus_terminal_panel_on(token, Some(id), window, cx);
    }

    /// ⌘3 `focusTerminalPanel`: open the dock and put keys in its shell (retrying while
    /// the first pane spawns).
    pub(crate) fn focus_terminal_panel(
        &mut self,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_terminal_panel_on(token, None, window, cx);
    }

    fn focus_terminal_panel_on(
        &mut self,
        token: u64,
        tab: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.props.workspace_id.clone();
        if id.is_empty() {
            return;
        }
        self.state
            .update(cx, |s, cx| s.set_terminal_dock_open(&id, true, cx));
        cx.spawn_in(window, async move |this, cx| {
            for i in 0..9 {
                if i > 0 {
                    cx.background_executor()
                        .timer(Duration::from_millis(40))
                        .await;
                }
                let done = this
                    .update_in(cx, |o, window, cx| {
                        if o.root_token != token || o.props.workspace_id != id {
                            return true;
                        }
                        o.ensure_dock(window, cx);
                        if let Some((_, d)) = o.dock.clone() {
                            let shown = d.update(cx, |d, cx| match &tab {
                                Some(t) => d.show_tab(t, window, cx),
                                None => {
                                    d.focus_active(window, cx);
                                    true
                                }
                            });
                            return shown && d.read(cx).contains_focus(window, cx);
                        }
                        false
                    })
                    .unwrap_or(true);
                if done {
                    return;
                }
            }
        })
        .detach();
    }

    /// `restoreChromeFocus`: keys back where this workspace last had them (A→B→A). It runs
    /// frames after it was queued: focus moved since (`queued` is what had it then), such as a
    /// composer click or launch focusing the restored chat, wins.
    pub(crate) fn restore_chrome_focus(
        &mut self,
        zone: FocusZone,
        token: u64,
        queued: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.props.main_blocked || self.root_token != token || window.focused(cx) != queued {
            return;
        }
        // Behind another route the shell is not laid out: focus there would leave keys no
        // path to the shell. Only the agent dock
        // shows, portaled into PR detail.
        let on_screen = self.state.read(cx).view == recur_view_core::ViewName::Detail
            || (zone == FocusZone::Agent && self.portal_agent_to_pr(cx));
        if !on_screen {
            return;
        }
        let code_or_terminal =
            |o: &mut Observatory, window: &mut Window, cx: &mut Context<Observatory>| {
                if o.center_hidden(cx) && o.maestro_panel_visible(cx) {
                    o.focus_agent_composer(token, cx);
                } else if o.term_is_center(cx) || (o.center_hidden(cx) && o.term_open(cx)) {
                    o.focus_terminal_panel(token, window, cx);
                } else if !o.center_hidden(cx) {
                    o.focus_code_panel(window, cx);
                }
            };
        match zone {
            FocusZone::Terminal => {
                if self.term_open(cx) && !self.props.workspace_id.is_empty() {
                    self.focus_terminal_panel(token, window, cx);
                    return;
                }
                code_or_terminal(self, window, cx);
            }
            FocusZone::Agent => {
                if self.maestro_panel_visible(cx) {
                    self.focus_agent_composer(token, cx);
                    return;
                }
                code_or_terminal(self, window, cx);
            }
            _ => {
                if self.center_hidden(cx)
                    || self.term_is_center(cx)
                    || self.view_mode != recur_editor::view_state::EditorViewMode::Code
                {
                    code_or_terminal(self, window, cx);
                    return;
                }
                self.sync_editors(window, cx);
                let target = if self.focused_pane == Pane::Split && self.split_open {
                    self.split_editor.clone()
                } else {
                    self.main_editor.clone()
                };
                let Some(t) = target else {
                    code_or_terminal(self, window, cx);
                    return;
                };
                t.update(cx, |e, cx| e.focus(window, cx));
                if t.read(cx).has_focus(window) {
                    self.focus_zone = FocusZone::Editor;
                }
            }
        }
    }

    // ---- the dock's chrome ----

    /// The dock opened on this workspace (toolbar, ⌃`): put keys in the shell. The terminal
    /// maximize phase follows the store.
    pub(crate) fn dock_state_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.props.workspace_id.clone();
        let open = self.term_open(cx);
        if id != self.term_open_for_ws {
            self.term_open_for_ws = id.clone();
            self.term_was_open = open;
        } else {
            if open && !self.term_was_open && !self.props.main_blocked {
                let token = self.root_token;
                self.focus_terminal_panel(token, window, cx);
            }
            self.term_was_open = open;
        }
        let max = self.term_maximized(cx);
        if id != self.term_max_for_ws {
            self.term_max_for_ws = id;
            self.term_max_phase = TermMaxPhase::Idle;
            self.term_max_anim = None;
        }
        if open && max {
            if matches!(self.term_max_phase, TermMaxPhase::Enter | TermMaxPhase::Max) {
                return;
            }
            self.animate_term_fill(window, cx);
            return;
        }
        if !open {
            self.term_max_phase = TermMaxPhase::Idle;
            self.term_max_anim = None;
            return;
        }
        if matches!(self.term_max_phase, TermMaxPhase::Idle | TermMaxPhase::Exit) {
            return;
        }
        self.animate_term_shrink(cx);
    }

    fn rect_of(
        b: gpui_kit::Bounds<gpui_kit::Pixels>,
        obs: gpui_kit::Bounds<gpui_kit::Pixels>,
    ) -> OverlayRect {
        OverlayRect {
            top: f32::from(b.origin.y - obs.origin.y),
            left: f32::from(b.origin.x - obs.origin.x),
            width: f32::from(b.size.width),
            height: f32::from(b.size.height),
        }
    }

    /// The whole Observatory, in its own coordinates.
    pub(crate) fn full_rect(&self) -> OverlayRect {
        let obs = self.bounds.obs.get();
        OverlayRect {
            top: 0.,
            left: 0.,
            width: f32::from(obs.size.width),
            height: f32::from(obs.size.height),
        }
    }

    /// `restoreTargetRect`: back to `.obs-main` when it had the center, else the slot.
    pub(crate) fn restore_target_rect(&self) -> OverlayRect {
        let obs = self.bounds.obs.get();
        if self.overlay_keep_center {
            return Self::rect_of(self.bounds.main.get(), obs);
        }
        let slot = self.bounds.slot.get();
        if slot.size.width > gpui_kit::px(0.) {
            Self::rect_of(slot, obs)
        } else {
            self.full_rect()
        }
    }

    /// `animateTermFill`: FLIP the dock from its slot to the whole Observatory.
    fn animate_term_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reversing = self.term_max_phase == TermMaxPhase::Exit;
        if !reversing {
            self.overlay_keep_center = self.term_is_center(cx);
        }
        let obs = self.bounds.obs.get();
        let dock = self.bounds.dock.get();
        if dock.size.width <= gpui_kit::px(0.) || obs.size.width <= gpui_kit::px(0.) {
            self.term_max_phase = TermMaxPhase::Max;
            self.overlay_rect = self.full_rect();
            cx.notify();
            return;
        }
        let from = if reversing {
            self.overlay_rect
        } else {
            Self::rect_of(dock, obs)
        };
        if !reversing {
            self.term_slot_h = from.height;
        }
        self.overlay_rect = from;
        self.term_max_phase = TermMaxPhase::Enter;
        let root = self.root_token;
        self.focus_terminal_panel(root, window, cx);
        self.term_max_anim = Some((from, recur_ui::motion::now(cx)));
        cx.notify();
    }

    /// `animateTermShrink`: back to the slot (or `.obs-main` when it had the center).
    fn animate_term_shrink(&mut self, cx: &mut Context<Self>) {
        let obs = self.bounds.obs.get();
        let dock = self.bounds.dock.get();
        if dock.size.width <= gpui_kit::px(0.) || obs.size.width <= gpui_kit::px(0.) {
            self.term_max_phase = TermMaxPhase::Idle;
            self.term_max_anim = None;
            cx.notify();
            return;
        }
        let from = self.overlay_rect;
        self.term_max_phase = TermMaxPhase::Exit;
        self.term_max_anim = Some((from, recur_ui::motion::now(cx)));
        cx.notify();
    }

    /// Step the overlay rectangle on display frames over `TERM_MAX_MS`, then settle the phase.
    /// The terminals keep their grid while the box moves and refit once when it lands: a
    /// resize reflows the whole scrollback.
    pub(crate) fn step_term_anim(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((from, start)) = self.term_max_anim {
            let max = self.term_max_phase == TermMaxPhase::Enter;
            // The destination tracks layout while it animates (resize).
            let to = if max {
                self.full_rect()
            } else {
                self.restore_target_rect()
            };
            let t = recur_ui::motion::progress(start, Duration::from_millis(TERM_MAX_MS), cx);
            let e = recur_ui::motion::Easing::Bezier(0.22, 1., 0.36, 1.).apply(t);
            let lerp = |a: f32, b: f32| a + (b - a) * e;
            self.overlay_rect = OverlayRect {
                top: lerp(from.top, to.top),
                left: lerp(from.left, to.left),
                width: lerp(from.width, to.width),
                height: lerp(from.height, to.height),
            };
            if t >= 1. {
                self.term_max_anim = None;
                self.term_max_phase = if max {
                    TermMaxPhase::Max
                } else {
                    TermMaxPhase::Idle
                };
            } else {
                window.request_animation_frame();
            }
        }
        let held = self.term_max_anim.is_some();
        if let Some((_, d)) = &self.dock {
            let panes: Vec<_> = d.read(cx).panes.values().cloned().collect();
            for p in panes {
                p.update(cx, |v, cx| v.hold_size(held, cx));
            }
        }
    }

    // ---- full screen ----

    /// `setEditorFullscreen`: the editor pane fills a native full screen window.
    pub(crate) fn set_editor_fullscreen(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if on == self.editor_fullscreen {
            return;
        }
        self.editor_fullscreen = on;
        if on {
            self.reveal_fs_exit(cx);
            self.window_was_fullscreen = window.is_fullscreen();
            if !self.window_was_fullscreen {
                window.toggle_fullscreen();
            }
            window.focus(&self.main_focus, cx);
        } else if !self.window_was_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// The exit button shows for 1.5s after entering or on pointer movement.
    pub(crate) fn reveal_fs_exit(&mut self, cx: &mut Context<Self>) {
        self.fs_exit_visible = true;
        self.fs_exit_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |o, cx| {
                o.fs_exit_visible = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The window left full screen on its own (green button, ⌃⌘F).
    pub(crate) fn window_fullscreen_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        let fs = window.is_fullscreen();
        if self.last_window_fullscreen && !fs && self.editor_fullscreen {
            self.editor_fullscreen = false;
            cx.notify();
        }
        self.last_window_fullscreen = fs;
    }
}

/// The comparable part of [`SurfaceProps`] (its matchers and sets are rebuilt from these).
#[derive(Clone, PartialEq)]
pub(crate) struct ReviewSig {
    project_id: String,
    workspace_id: String,
    base_label: String,
    refresh: u64,
    active: bool,
    tab: ReviewTab,
    count: usize,
    excludes: Vec<String>,
    findings: recur_view_review::findings::FindingsByPath,
    dirty: Vec<String>,
    conflicted: Vec<String>,
    staged: Vec<String>,
    unstaged: Vec<String>,
    restore: Option<(String, f32)>,
}
