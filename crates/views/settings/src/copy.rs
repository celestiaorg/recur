//! Copy settings from this machine to another: which fields each group carries, and the
//! modal that picks the groups. One copy, no sync.

use std::collections::BTreeSet;

use gpui_kit::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px,
};
use recur_domain::{Settings, parse_model_ref, provider_label};
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::shadow::with_shadow;
use recur_ui::style::{MODAL_SHADOW, modal_panel, modal_scrim_centered};
use recur_ui::text::{TextStyled, span, text};

use crate::sections::models::{mode_model_ref, slot_title};
use crate::style::{Row, RowsCtx, copy, ctrl, rows, tbtn_label, tog, tokens};
use crate::view::MODEL_SLOTS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyGroup {
    Models,
    Workflows,
    Prs,
    Mcp,
    Skills,
    General,
    Keys,
}

impl CopyGroup {
    pub const ALL: [CopyGroup; 7] = [
        CopyGroup::Models,
        CopyGroup::Workflows,
        CopyGroup::Prs,
        CopyGroup::Mcp,
        CopyGroup::Skills,
        CopyGroup::General,
        CopyGroup::Keys,
    ];

    pub fn label(self) -> &'static str {
        match self {
            CopyGroup::Models => "Models",
            CopyGroup::Workflows => "Workflows",
            CopyGroup::Prs => "Pull requests",
            CopyGroup::Mcp => "MCP servers",
            CopyGroup::Skills => "Skills",
            CopyGroup::General => "General",
            CopyGroup::Keys => "API keys",
        }
    }
}

/// What the machine copied to offers.
#[derive(Clone, Debug, Default)]
pub struct There {
    pub providers: Vec<String>,
    /// Ids.
    pub policies: Vec<String>,
}

impl There {
    fn has(&self, provider: &str) -> bool {
        self.providers.iter().any(|p| p == provider)
    }

    fn has_policy(&self, id: &str) -> bool {
        let id = id.trim();
        id.is_empty() || self.policies.iter().any(|p| p == id)
    }
}

/// Copies `g`'s fields from `from` into `to`, and counts those that changed. A model slot or a
/// policy pick stays when `there` lacks what it names, and so does a key `from` lacks.
fn take(g: CopyGroup, from: &Settings, to: &mut Settings, there: &There) -> usize {
    let mut n = 0;
    macro_rules! fields {
        ($($f:ident),*) => {{$(
            if to.$f != from.$f {
                to.$f = from.$f.clone();
                n += 1;
            }
        )*}};
    }
    macro_rules! slots {
        ($(($m:ident, $fl:ident)),*) => {$(
            if from.$m.is_empty() || there.has(&parse_model_ref(&from.$m).provider) {
                fields!($m, $fl);
            }
        )*};
    }
    match g {
        CopyGroup::Models => {
            slots!(
                (model_ask, flags_ask),
                (model_plan, flags_plan),
                (model_agent, flags_agent),
                (model_review, flags_review),
                (model_loop, flags_loop),
                (model_workspace_title, flags_workspace_title)
            );
            fields!(child_workspace_model);
        }
        CopyGroup::Workflows => {
            fields!(
                default_loop,
                max_loops,
                disabled_bundle_loops,
                disabled_bundle_roles,
                disabled_bundle_policies
            );
            if there.has_policy(&from.default_policy) {
                fields!(default_policy);
            }
            let mut picks = from.loop_policies.clone();
            picks.retain(|_, p| there.has_policy(p));
            for (l, p) in &to.loop_policies {
                if from.loop_policies.contains_key(l) && !picks.contains_key(l) {
                    picks.insert(l.clone(), p.clone());
                }
            }
            if to.loop_policies != picks {
                to.loop_policies = picks;
                n += 1;
            }
        }
        CopyGroup::Prs => fields!(
            default_merge_method,
            default_update_base_method,
            default_squash_commit_message,
            default_merge_commit_message,
            auto_update_conflicts,
            auto_fix_checks,
            auto_address_review,
            conventional_commits
        ),
        CopyGroup::Mcp => fields!(mcp_servers),
        CopyGroup::Skills => fields!(disabled_skills),
        CopyGroup::General => fields!(
            max_agents,
            agent_turn_timeout_minutes,
            permission_timeout_minutes,
            branch_name_prefix,
            branch_prefix_mode,
            branch_prefix_custom,
            queue_follow_ups,
            scheduled_workspace_keep,
            prevent_sleep_while_agents_run,
            bypass_permissions,
            simplify
        ),
        CopyGroup::Keys => {
            for (f, t) in [
                (&from.cursor_api_key, &mut to.cursor_api_key),
                (&from.codex_api_key, &mut to.codex_api_key),
                (&from.linear_api_key, &mut to.linear_api_key),
                (&from.linear_team_key, &mut to.linear_team_key),
            ] {
                if !f.is_empty() && f != t {
                    t.clone_from(f);
                    n += 1;
                }
            }
        }
    }
    n
}

/// `to` with `groups` copied from `from`.
pub fn copy_settings(
    from: &Settings,
    to: &Settings,
    groups: &[CopyGroup],
    there: &There,
) -> Settings {
    let mut out = to.clone();
    for g in groups {
        take(*g, from, &mut out, there);
    }
    out
}

/// How many of `g`'s values a copy would change.
pub fn differences(from: &Settings, to: &Settings, g: CopyGroup, there: &There) -> usize {
    take(g, from, &mut to.clone(), there)
}

/// The model slots a copy leaves alone: slot, the model it stays on, the missing provider.
pub fn kept_models(
    from: &Settings,
    to: &Settings,
    there: &There,
) -> Vec<(&'static str, String, String)> {
    MODEL_SLOTS
        .iter()
        .filter_map(|slot| {
            let mine = mode_model_ref(Some(from), slot);
            let theirs = mode_model_ref(Some(to), slot);
            let p = parse_model_ref(&mine).provider;
            (mine != theirs && !there.has(&p)).then_some((*slot, theirs, p))
        })
        .collect()
}

/// The picked policies a copy leaves out, by id.
pub fn missing_policies(from: &Settings, there: &There) -> BTreeSet<String> {
    from.loop_policies
        .values()
        .chain([&from.default_policy])
        .filter(|p| !there.has_policy(p))
        .cloned()
        .collect()
}

/// MCP servers that run a program by its absolute path here.
pub fn absolute_mcp(from: &Settings) -> Vec<(String, String)> {
    from.mcp_servers
        .iter()
        .filter(|s| s.transport == "stdio" && std::path::Path::new(&s.command).is_absolute())
        .map(|s| {
            let name = if s.name.is_empty() { &s.id } else { &s.name };
            (name.clone(), s.command.clone())
        })
        .collect()
}

/// What this machine is called in the copy button and modal.
pub fn this_machine() -> &'static str {
    if cfg!(target_os = "macos") {
        "this Mac"
    } else {
        "this computer"
    }
}

pub enum CopyEvent {
    Close,
    Copy(Vec<CopyGroup>),
}

pub struct CopyModal {
    focus: FocusHandle,
    from: Settings,
    to: Settings,
    name: String,
    there: There,
    on: Vec<CopyGroup>,
}

impl EventEmitter<CopyEvent> for CopyModal {}

impl Focusable for CopyModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CopyModal {
    /// `there` is what `name` offers.
    pub fn new(
        from: Settings,
        to: Settings,
        name: String,
        there: There,
        cx: &mut Context<Self>,
    ) -> Self {
        let on = CopyGroup::ALL
            .into_iter()
            .filter(|g| *g != CopyGroup::Keys)
            .collect();
        CopyModal {
            focus: cx.focus_handle(),
            from,
            to,
            name,
            there,
            on,
        }
    }

    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = tokens(cx);
        let name = self.name.clone();
        let mut list = Vec::new();
        let mut any = false;
        for g in CopyGroup::ALL {
            let n = differences(&self.from, &self.to, g, &self.there);
            let on = self.on.contains(&g);
            any |= on && n > 0;
            let notes: Vec<String> = match g {
                CopyGroup::Models => kept_models(&self.from, &self.to, &self.there)
                    .into_iter()
                    .map(|(slot, theirs, p)| {
                        format!(
                            "{} stays on {theirs}: {} isn't set up on {name}.",
                            slot_title(slot),
                            provider_label(&p)
                        )
                    })
                    .collect(),
                CopyGroup::Workflows => missing_policies(&self.from, &self.there)
                    .into_iter()
                    .map(|p| {
                        format!("{p} isn't on {name}. Workflows that use it are not changed there.")
                    })
                    .collect(),
                CopyGroup::Mcp => absolute_mcp(&self.from)
                    .into_iter()
                    .map(|(s, cmd)| format!("{s} runs {cmd}, which may not exist on {name}."))
                    .collect(),
                _ => Vec::new(),
            };
            let count = match n {
                0 => "The same on both.".to_string(),
                1 => "1 value differs.".to_string(),
                n => format!("{n} values differ."),
            };
            let id = format!("copy-{}", g.label());
            let mut about = copy(&id, g.label(), Some(vec![span(count)]), cx);
            for (i, note) in notes.into_iter().enumerate() {
                let sel = format!("copy-note={note}");
                about = about.child(
                    div().mt(px(4.)).debug_selector(move || sel.clone()).child(
                        text(note)
                            .id(SharedString::from(format!("{id}:note:{i}")))
                            .size(12.)
                            .leading(1.4)
                            .color(t.amber),
                    ),
                );
            }
            list.push(
                Row::new().child(about).child(
                    ctrl().child(
                        tog(
                            SharedString::from(id.clone()),
                            format!("copy {}", g.label()),
                            on,
                            false,
                            cx,
                        )
                        .on_click(cx.guarded_listener(
                            move |m, _, _, cx| {
                                match on {
                                    true => m.on.retain(|x| *x != g),
                                    false => m.on.push(g),
                                }
                                cx.notify();
                            },
                        )),
                    ),
                ),
            );
        }
        let head = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pt(px(16.))
            .px(px(16.))
            .pb(px(14.))
            .child(
                text(format!("Copy settings from {}", this_machine()))
                    .size(14.)
                    .weight(weight::SEMIBOLD)
                    .color(t.text),
            )
            .child(
                text(format!(
                    "To {}. Once: later changes here stay here.",
                    self.name
                ))
                .size(12.5)
                .color(t.muted),
            );
        let groups = self.on.clone();
        let mut go = crate::sections::modal::go_button("copy-go", "Copy", !any, cx)
            .debug_selector(move || format!("btn:Copy:{}", if any { "on" } else { "off" }));
        if any {
            go = go.on_click(
                cx.guarded_listener(move |_, _, _, cx| cx.emit(CopyEvent::Copy(groups.clone()))),
            );
        }
        let cancel = tbtn_label("copy-cancel", "Cancel", false, cx)
            .debug_selector(|| "btn:Cancel copy".into())
            .on_click(cx.guarded_listener(|_, _, _, cx| cx.emit(CopyEvent::Close)));
        let foot = crate::sections::modal::foot(
            vec![go.into_any_element(), cancel.into_any_element()],
            None,
        );
        let panel = modal_panel(cx)
            .w_full()
            .debug_selector(|| "copy-modal".into())
            .child(head)
            .child(div().px(px(16.)).child(rows(
                RowsCtx {
                    sides: true,
                    in_group: false,
                    more: false,
                },
                list,
                window,
                cx,
            )))
            .child(foot);
        let width = 520f32.min(f32::from(window.viewport_size().width) - 32.);
        let panel = with_shadow(panel, &MODAL_SHADOW, 16.)
            .id("copy-modal")
            .w(px(width))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        modal_scrim_centered(panel)
            .id("v-copy-settings")
            .track_focus(&self.focus)
            .occlude()
            .on_key_down(cx.guarded_listener(|_, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cx.emit(CopyEvent::Close);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.guarded_listener(|_, _, _, cx| cx.emit(CopyEvent::Close)),
            )
    }
}

impl Render for CopyModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recur_domain::McpServer;

    fn all() -> There {
        There {
            providers: vec!["cursor".into(), "codex".into()],
            policies: vec!["recur.policies.cautious".into()],
        }
    }

    fn local() -> Settings {
        Settings {
            model_agent: "cursor/composer-2.5".into(),
            model_ask: "codex/gpt-5.5".into(),
            child_workspace_model: "mode".into(),
            default_loop: "ship".into(),
            max_loops: 2,
            conventional_commits: true,
            auto_fix_checks: Some(false),
            mcp_servers: vec![McpServer {
                id: "fs".into(),
                transport: "stdio".into(),
                command: "/opt/bin/fs-mcp".into(),
                ..Default::default()
            }],
            disabled_skills: vec!["simplify".into()],
            max_agents: 3,
            bypass_permissions: true,
            branch_name_prefix: Some("jd".into()),
            cursor_api_key: "key_local".into(),
            linear_team_key: "ENG".into(),
            codex_chat_gpt_auth: true,
            chat_gpt_account_id: "acct".into(),
            codex_bin_path: "/usr/local/bin/codex".into(),
            new_projects_dir: "/Users/me/src".into(),
            use_native_title_bar: true,
            disabled_providers: vec!["cursor".into()],
            bundle_values: [("x".to_string(), "y".to_string())].into(),
            disabled_bundle_commands: vec!["fmt".into()],
            ..Default::default()
        }
    }

    fn remote() -> Settings {
        Settings {
            codex_api_key: recur_domain::REDACTED.into(),
            max_agents: 8,
            ..Default::default()
        }
    }

    #[test]
    fn each_group_copies_only_its_fields() {
        let (from, to) = (local(), remote());
        let only = |g| copy_settings(&from, &to, &[g], &all());

        let m = only(CopyGroup::Models);
        assert_eq!(m.model_agent, "cursor/composer-2.5");
        assert_eq!(m.child_workspace_model, "mode");
        assert_eq!(m.max_agents, 8);

        let w = only(CopyGroup::Workflows);
        assert_eq!((w.default_loop.as_str(), w.max_loops), ("ship", 2));
        assert!(w.model_agent.is_empty());

        let p = only(CopyGroup::Prs);
        assert!(p.conventional_commits);
        assert_eq!(p.auto_fix_checks, Some(false));
        assert!(p.mcp_servers.is_empty());

        assert_eq!(only(CopyGroup::Mcp).mcp_servers, from.mcp_servers);
        assert_eq!(only(CopyGroup::Skills).disabled_skills, ["simplify"]);

        let g = only(CopyGroup::General);
        assert_eq!(g.max_agents, 3);
        assert!(g.bypass_permissions);
        assert_eq!(g.branch_name_prefix.as_deref(), Some("jd"));
        assert!(g.disabled_skills.is_empty());
    }

    #[test]
    fn what_belongs_to_a_machine_never_goes() {
        let (from, to) = (local(), remote());
        let out = copy_settings(&from, &to, &CopyGroup::ALL, &all());
        assert!(!out.codex_chat_gpt_auth);
        assert!(out.chat_gpt_account_id.is_empty());
        assert!(out.codex_bin_path.is_empty() && out.new_projects_dir.is_empty());
        assert!(!out.use_native_title_bar);
        assert!(out.disabled_providers.is_empty());
        assert!(out.bundle_values.is_empty());
        assert!(out.disabled_bundle_commands.is_empty());
    }

    #[test]
    fn keys_go_only_when_chosen_and_never_blank_one() {
        let (from, to) = (local(), remote());
        let without = copy_settings(&from, &to, &[CopyGroup::General], &all());
        assert!(without.cursor_api_key.is_empty());
        let with = copy_settings(&from, &to, &[CopyGroup::Keys], &all());
        assert_eq!(with.cursor_api_key, "key_local");
        assert_eq!(with.linear_team_key, "ENG");
        assert_eq!(
            with.codex_api_key,
            recur_domain::REDACTED,
            "none here: theirs stays"
        );
        assert_eq!(differences(&from, &to, CopyGroup::Keys, &all()), 2);
    }

    #[test]
    fn a_model_whose_provider_is_missing_stays() {
        let (from, to) = (local(), remote());
        let has = There {
            providers: vec!["codex".into()],
            ..There::default()
        };
        let out = copy_settings(&from, &to, &[CopyGroup::Models], &has);
        assert_eq!(out.model_ask, "codex/gpt-5.5");
        assert!(out.model_agent.is_empty(), "no Cursor there");
        assert_eq!(differences(&from, &to, CopyGroup::Models, &has), 2);
        let kept = kept_models(&from, &to, &has);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "agent");
        assert_eq!(kept[0].2, "cursor");
    }

    #[test]
    fn a_policy_only_this_machine_has_stays() {
        let mine = "user.policies.night-shift";
        let picks = |l: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
            l.iter()
                .map(|(l, p)| (l.to_string(), p.to_string()))
                .collect()
        };
        let from = Settings {
            default_policy: mine.into(),
            loop_policies: picks(&[
                ("docs", mine),
                ("pr", "recur.policies.cautious"),
                ("review", mine),
            ]),
            ..local()
        };
        let to = Settings {
            default_policy: "theirs".into(),
            loop_policies: picks(&[("docs", "theirs"), ("old", "theirs")]),
            ..remote()
        };
        let out = copy_settings(&from, &to, &[CopyGroup::Workflows], &all());
        assert_eq!(out.default_policy, "theirs");
        assert_eq!(
            out.loop_policies,
            picks(&[("docs", "theirs"), ("pr", "recur.policies.cautious")])
        );
        assert_eq!(missing_policies(&from, &all()), [mine.to_string()].into());
    }

    #[test]
    fn absolute_commands_are_named() {
        assert_eq!(
            absolute_mcp(&local()),
            [("fs".to_string(), "/opt/bin/fs-mcp".to_string())]
        );
    }
}
