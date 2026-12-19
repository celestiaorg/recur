//! Workflows: the default workflow, the policy each workflow starts with, and the policies.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, Focusable, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use recur_engine::view::loops::{
    LoopInfo, autonomy_from_policy_id, default_policy_id, enabled_loops, enabled_policies,
    fallback_policies, loop_select_options, policy_select_options,
};
use recur_services::api::PolicyInfo;
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::style::button_label;
use recur_ui::text::{TextStyled, span, text};
use recur_ui::widgets::{
    Select, SelectEvent, SelectOption, SettingsGroup, TriggerStyle, settings_group, settings_groups,
};
use recur_ui::{IconName, icon};
use recur_view_core::call;

use super::modal::{Form, Parts, body, cancel_button, foot, go_button};
use crate::field::FieldOpts;
use crate::style::{
    InpStyle, Row, RowsCtx, copy, ctrl, danger_btn, field_msg, hsla, inp, rows, seg, seg_btn, stop,
    tbtn_label, title, tokens,
};
use crate::view::SettingsView;

const GROUP_ROWS: RowsCtx = RowsCtx {
    sides: true,
    in_group: true,
    more: false,
};

/// The name of the user bundle Settings saves policies into.
const USER_POLICIES_BUNDLE: &str = "Policies";

/// Worst first: the engine's id, its label and its icon.
const SEVERITIES: [(&str, &str, IconName); 5] = [
    ("critical", "Critical", IconName::SevCritical),
    ("high", "High", IconName::SevHigh),
    ("medium", "Medium", IconName::SevMedium),
    ("low", "Low", IconName::SevLow),
    ("info", "Info", IconName::SevInfo),
];

/// The policy open in the modal.
#[derive(Default)]
pub(crate) struct PolicyForm {
    draft: Option<PolicyInfo>,
    /// The policy as it was opened.
    was: PolicyInfo,
    error: String,
    saving: bool,
    confirming: bool,
}

fn options(list: Vec<recur_engine::view::loops::SelectOption>) -> Vec<SelectOption> {
    list.into_iter()
        .map(|o| {
            let s = SelectOption::new(o.value, o.label);
            if o.hint.is_empty() { s } else { s.hint(o.hint) }
        })
        .collect()
}

/// The hint pickers show for a policy, from what it does.
pub(crate) fn policy_hint(p: &PolicyInfo) -> String {
    let fix = match p.fix_from.as_str() {
        "info" => "Close every finding".to_owned(),
        "critical" => "Fix critical only".to_owned(),
        "" => "No findings bar".to_owned(),
        l => format!("Fix {l} and up"),
    };
    let plan = match p.plan_approval.as_str() {
        "always" => "; pause on every plan",
        "never" => "; skip plan approval",
        _ => "",
    };
    let rounds = if p.max_rounds == 1 { "round" } else { "rounds" };
    format!(
        "{fix}{plan}; {} after {} {rounds}",
        p.on_max_rounds, p.max_rounds
    )
}

impl SettingsView {
    pub(crate) fn loops_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = self.settings(cx).cloned();
        let loops = enabled_loops(&self.catalog_loops, s.as_ref());
        let policies = enabled_policies(&self.catalog_policies, s.as_ref());
        let backdrop = tokens(cx).bg;

        let l = self.default_loop.clone();
        if self.props_changed("loop-select", format!("{:?}", (&l, &loops))) {
            let opts = options(loop_select_options(&loops));
            self.loop_select.update(cx, |x, cx| {
                x.set_disabled(opts.is_empty().then_some(backdrop), cx);
                x.set_options(opts, cx);
                x.set_value(l, cx);
            });
        }
        let head = rows(
            RowsCtx {
                sides: false,
                in_group: false,
                more: false,
            },
            vec![
                Row::new()
                    .child(copy(
                        "default-loop",
                        "Default workflow",
                        Some(vec![span(
                            "Used on New Task and when a workspace has not picked its own.",
                        )]),
                        cx,
                    ))
                    .child(ctrl().child(self.loop_select.clone())),
            ],
            window,
            cx,
        );

        let mut each = Vec::new();
        for lp in &loops {
            let sel = self.policy_select(lp, window, cx);
            let p = default_policy_id(s.as_ref(), &lp.id);
            let props = format!("{:?}", (&p, &policies));
            if self.props_changed(&format!("policy-select:{}", lp.id), props) {
                let opts = options(policy_select_options(&policies));
                sel.update(cx, |x, cx| {
                    x.set_disabled(opts.is_empty().then_some(backdrop), cx);
                    x.set_options(opts, cx);
                    x.set_value(p, cx);
                });
            }
            let name = if lp.name.is_empty() { &lp.id } else { &lp.name };
            let hint = (!lp.hint.is_empty()).then(|| vec![span(lp.hint.clone())]);
            each.push(
                Row::new()
                    .child(copy(&format!("loop-{}", lp.id), name.clone(), hint, cx))
                    .child(ctrl().child(div().min_w(px(150.)).child(sel))),
            );
        }
        let mut groups = settings_groups().child(head).child(
            settings_group("grp-loop-policies", "Policy for each workflow")
                .blurb("What a new run starts with. New Task and the chat can pick another.")
                .child(rows(GROUP_ROWS, each, window, cx)),
        );
        // Policies are bundles on this machine.
        if self.scope.is_none() {
            groups = groups.child(self.policies_group(window, cx));
        }
        groups.into_any_element()
    }

    /// The policy picker of workflow `lp`, made on first use.
    fn policy_select(
        &mut self,
        lp: &LoopInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Select> {
        if let Some(s) = self.policy_selects.get(&lp.id) {
            return s.clone();
        }
        let name = if lp.name.is_empty() { &lp.id } else { &lp.name };
        let label = format!("{name} policy");
        let sel = cx.new(|cx| {
            Select::new(Vec::new(), window, cx)
                .label(label)
                .trigger_icon(IconName::Shield)
                .trigger_style(TriggerStyle {
                    ui_font: true,
                    ..Default::default()
                })
        });
        let id = lp.id.clone();
        self._subs.push(cx.guarded_subscribe(
            &sel,
            move |this: &mut Self, _, ev: &SelectEvent, cx| {
                if let SelectEvent::Change(v) = ev {
                    this.persist_loop_policy(id.clone(), v.to_string(), cx);
                }
            },
        ));
        self.policy_selects.insert(lp.id.clone(), sel.clone());
        sel
    }

    fn policies_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> SettingsGroup {
        let mut list = Vec::new();
        for p in self.policies.clone() {
            let edited = p.source_root == "user" && p.bundle_name == USER_POLICIES_BUNDLE;
            let hint = if p.hint.is_empty() {
                policy_hint(&p)
            } else {
                p.hint.clone()
            };
            let mut about = vec![span(hint)];
            if edited && resets(&p.id) {
                about.push(span(". Edited"));
            }
            let sel = format!("btn:Edit {}", p.name);
            list.push(
                Row::new()
                    .child(copy(
                        &format!("policy-{}", p.id),
                        p.name.clone(),
                        Some(about),
                        cx,
                    ))
                    .child(
                        ctrl().child(
                            tbtn_label(
                                SharedString::from(format!("policy-edit-{}", p.id)),
                                "Edit",
                                false,
                                cx,
                            )
                            .debug_selector(move || sel.clone())
                            .on_click(cx.guarded_listener(
                                move |this, _, _, cx| this.open_policy(p.clone(), cx),
                            )),
                        ),
                    ),
            );
        }
        settings_group("grp-policies", "Policies")
            .blurb("How hard a workflow pushes before it asks you. Edits apply everywhere a policy is used.")
            .child(rows(GROUP_ROWS, list, window, cx))
            .child(
                div().flex().mt(px(12.)).child(
                    tbtn_label("policy-new", "New policy", false, cx)
                        .debug_selector(|| "btn:New policy".into())
                        .on_click(cx.guarded_listener(|this, _, window, cx| {
 this.new_policy(window, cx)
})),
                ),
            )
    }

    /// The Loops effect: the bundle catalogs (kept as the shipped fallbacks when empty).
    pub(crate) fn load_loops(&mut self, g: u64, cx: &mut Context<Self>) {
        let svc = self.vcx.services.clone();
        cx.spawn(async move |this, cx| {
            let loops = svc.bundle.list_loops().await.unwrap_or_default();
            let policies = svc.bundle.list_policies().await.unwrap_or_default();
            let _ = this.update(cx, |v, cx| {
                if !v.fx.live("section", g) {
                    return;
                }
                if !loops.is_empty() {
                    v.catalog_loops = loops
                        .into_iter()
                        .map(|l| LoopInfo {
                            id: l.id,
                            name: l.name,
                            hint: l.hint,
                        })
                        .collect();
                }
                if !policies.is_empty() {
                    v.catalog_policies = policies
                        .iter()
                        .map(|p| recur_engine::view::loops::PolicyInfo {
                            id: p.id.clone(),
                            name: p.name.clone(),
                            hint: p.hint.clone(),
                        })
                        .collect();
                    v.policies = policies;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves the default workflow, or the policy workflow `l` starts with when `p` is given.
    /// The legacy autonomy follows the default workflow's policy.
    pub(crate) fn persist_loop_policy(&mut self, l: String, p: String, cx: &mut Context<Self>) {
        let own = !p.is_empty();
        if !own {
            self.default_loop = l.clone();
        }
        let saved = self.patch(
            false,
            move |s| match own {
                true => {
                    s.loop_policies.insert(l, p);
                }
                false => s.default_loop = l,
            },
            cx,
        );
        // The legacy autonomy is this machine's policy.
        if self.scope.is_some() {
            saved.detach();
            cx.notify();
            return;
        }
        let state = self.vcx.state.clone();
        let services = self.vcx.services.clone();
        cx.spawn(async move |_, cx| {
            let Some(set) = saved.await else { return };
            let loop_id = recur_engine::view::loops::default_loop_id(Some(&set));
            let a = autonomy_from_policy_id(&default_policy_id(Some(&set), &loop_id));
            let Some(mut policy) = cx.update(|cx| state.read(cx).policy.clone()) else {
                return;
            };
            if policy.autonomy.as_str() == a {
                return;
            }
            policy.autonomy = a.into();
            if let Some(saved) = call(
                cx,
                services.policy.set_policy(&policy),
                "Could not save policy",
            )
            .await
            {
                cx.update(|cx| {
                    state.update(cx, |s, cx| {
                        s.policy = Some(saved);
                        cx.notify();
                    })
                });
            }
        })
        .detach();
        cx.notify();
    }

    // ---- the policy form ----

    /// Opens a form that starts as Balanced.
    pub fn new_policy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_policy(
            PolicyInfo {
                max_rounds: 4,
                on_max_rounds: "escalate".into(),
                plan_approval: "if_structured".into(),
                extend_rounds: 2,
                fix_from: "medium".into(),
                ..PolicyInfo::default()
            },
            cx,
        );
        let name = self.field("pol-f-name", FieldOpts::default(), window, cx);
        window.focus(&Focusable::focus_handle(name.read(cx), cx), cx);
    }

    /// Opens the form of the listed policy `name`.
    pub fn open_policy_named(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(p) = self.policies.iter().find(|p| p.name == name).cloned() {
            self.open_policy(p, cx);
        }
    }

    fn open_policy(&mut self, mut p: PolicyInfo, cx: &mut Context<Self>) {
        self.close_policy(cx);
        // A policy without its own leaves them to the autonomy.
        if p.extend_rounds < 1 {
            let autonomy = self.vcx.state.read(cx).policy.as_ref();
            let autonomy = autonomy.map(|p| p.autonomy.clone()).unwrap_or_default();
            p.extend_rounds = recur_engine::loops::converge::cap_extension(&autonomy);
        }
        self.policy_form.was = p.clone();
        self.policy_form.draft = Some(p);
        self.open_form(Form::Policy, cx);
    }

    pub(super) fn close_policy(&mut self, cx: &mut Context<Self>) {
        self.drop_fields("pol-f-");
        self.policy_form = PolicyForm::default();
        cx.notify();
    }

    fn edit_policy(&mut self, f: impl FnOnce(&mut PolicyInfo), cx: &mut Context<Self>) {
        if let Some(p) = &mut self.policy_form.draft {
            f(p);
        }
        cx.notify();
    }

    /// The draft with its typed name. A shipped policy keeps its own.
    fn policy_draft(&self, cx: &App) -> Option<PolicyInfo> {
        let mut p = self.policy_form.draft.clone()?;
        if !is_shipped(&p.id) && self.fields.contains_key("pol-f-name") {
            p.name = self.field_value("pol-f-name", cx).trim().to_owned();
        }
        Some(p)
    }

    /// The severities, worst first, filled down to the lowest one a run must fix.
    fn severity_bar(&self, p: &PolicyInfo, cx: &mut Context<Self>) -> Div {
        let t = tokens(cx);
        let floor = SEVERITIES.iter().position(|s| s.0 == p.fix_from);
        let mut bar = seg(cx).w_full();
        for (i, (id, label, icon_name)) in SEVERITIES.into_iter().enumerate() {
            let on = floor.is_some_and(|f| i <= f);
            let tint = match id {
                "critical" | "high" => t.coral,
                "medium" => t.amber,
                _ => t.text,
            };
            let (first, last) = (i == 0, floor == Some(i));
            let sel = format!("seg:Must fix:{label}{}", if on { ":on" } else { "" });
            bar = bar.child(
                stop(
                    div().id(SharedString::from(format!("pol-fix-{id}"))),
                    false,
                    cx,
                )
                .debug_selector(move || sel.clone())
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .py(px(5.))
                .cursor_pointer()
                .when(on, |d| d.bg(hsla(t.pane_2)))
                .when(on && first, |d| d.rounded_l(px(4.)))
                .when(on && last, |d| d.rounded_r(px(4.)))
                .child(
                    icon(icon_name)
                        .size(px(12.))
                        .color(hsla(if on { tint } else { t.faint })),
                )
                .child(
                    div()
                        .text_color(hsla(if on { t.text } else { t.faint }))
                        .child(button_label(label, 11.5, weight::MEDIUM)),
                )
                .on_click(cx.guarded_listener(move |this, _, _, cx| {
                    this.edit_policy(|p| p.fix_from = id.into(), cx)
                })),
            );
        }
        bar
    }

    /// Equal segments over one of the draft's words.
    fn policy_seg(
        &self,
        name: &'static str,
        now: &str,
        all: &[(&'static str, &'static str)],
        of: fn(&mut PolicyInfo) -> &mut String,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut s = seg(cx).flex_1().min_w_0();
        for &(v, label) in all {
            let on = v == now;
            let sel = format!("seg:{name}:{label}{}", if on { ":on" } else { "" });
            let id = SharedString::from(format!("pol-{name}-{v}"));
            s = s.child(
                stop(seg_btn(id, label, on, false, 8., cx), false, cx)
                    .debug_selector(move || sel.clone())
                    .flex_1()
                    .justify_center()
                    .on_click(cx.guarded_listener(move |this, _, _, cx| {
                        this.edit_policy(|p| *of(p) = v.into(), cx)
                    })),
            );
        }
        s
    }

    /// `- n +` over one of the draft's numbers, at least 1.
    fn policy_stepper(
        &self,
        name: &'static str,
        now: i64,
        of: fn(&mut PolicyInfo) -> &mut i64,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = tokens(cx);
        let step = |by: i64, word: &'static str, name_: IconName, cx: &mut Context<Self>| {
            let off = now + by < 1;
            let fg = if off { t.faint } else { t.muted };
            let id = SharedString::from(format!("pol-{name}-{word}"));
            stop(div().id(id), off, cx)
                .debug_selector(move || format!("btn:{name} {word}"))
                .flex()
                .items_center()
                .justify_center()
                .w(px(24.))
                .py(px(5.))
                .rounded(px(4.))
                .child(icon(name_).size(px(12.)).color(hsla(fg)))
                .when(!off, |d| {
                    d.cursor_pointer()
                        .hover(move |s| s.bg(hsla(t.pane_2)))
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.edit_policy(|p| *of(p) = now + by, cx)
                        }))
                })
        };
        let (less, more) = (
            step(-1, "less", IconName::Minus, cx),
            step(1, "more", IconName::Plus, cx),
        );
        seg(cx)
            .flex_none()
            .items_center()
            .debug_selector(move || format!("num:{name}={now}"))
            .child(less)
            .child(
                div()
                    .w(px(24.))
                    .flex()
                    .justify_center()
                    .text_color(hsla(t.text))
                    .child(button_label(now.to_string(), 12., weight::SEMIBOLD)),
            )
            .child(more)
    }

    pub(super) fn policy_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Parts {
        let Some(p) = self.policy_draft(cx) else {
            return Parts {
                title: "Policy".to_owned(),
                body: body(),
                foot: None,
            };
        };
        let t = tokens(cx);
        let new = p.id.is_empty();
        let shipped = is_shipped(&p.id);
        let resets = resets(&p.id);
        let words = |s: &'static str| text(s).size(12.5).leading(1.45).color(t.muted);
        let part = |label: &'static str, cx: &App| {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .min_w_0()
                .child(title(label, cx))
        };
        let mut form = body().gap(px(22.)).pt(px(10.)).pb(px(8.));
        if !shipped {
            let fresh = !self.fields.contains_key("pol-f-name");
            let mut field = self.field("pol-f-name", FieldOpts::default(), window, cx);
            if fresh {
                self.field_rewrite("pol-f-name", p.name.clone());
                field = self.field("pol-f-name", FieldOpts::default(), window, cx);
            }
            let name = inp(
                &field,
                &"Night shift".into(),
                InpStyle {
                    family_ui: true,
                    ..InpStyle::BASE
                },
                window,
                cx,
            );
            form = form.child(
                part("Name", cx).child(
                    div()
                        .flex()
                        .debug_selector(|| "inp:Policy name".into())
                        .child(name),
                ),
            );
        }
        form = form
            .child(part("Must fix", cx).child(self.severity_bar(&p, cx)))
            .child(part("Wait for me to approve", cx).child(self.policy_seg(
                "Plan approval",
                &p.plan_approval,
                &[
                    ("always", "Every plan"),
                    ("if_structured", "Plans with steps"),
                    ("never", "Never"),
                ],
                |p| &mut p.plan_approval,
                cx,
            )));
        let limit = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(self.policy_stepper("Rounds", p.max_rounds, |p| &mut p.max_rounds, cx))
            .child(words("then"))
            .child(self.policy_seg(
                "At the limit",
                &p.on_max_rounds,
                &[
                    ("escalate", "Ask me"),
                    ("proceed", "Move on"),
                    ("fail", "Fail"),
                ],
                |p| &mut p.on_max_rounds,
                cx,
            ));
        // One height for all three, so choosing does not move the footer.
        let after = div().flex().items_center().gap(px(10.)).h(px(28.));
        let after = match p.on_max_rounds.as_str() {
            "proceed" => after.child(words("Continues with any findings still open.")),
            "fail" => after.child(words("Stops the run and marks it failed.")),
            _ => after
                .child(words("Keep iterating adds"))
                .child(self.policy_stepper(
                    "Extra rounds",
                    p.extend_rounds,
                    |p| &mut p.extend_rounds,
                    cx,
                ))
                .child(words("more rounds")),
        };
        form = form.child(part("Review rounds", cx).child(limit).child(after));
        if !self.policy_form.error.is_empty() {
            let e = self.policy_form.error.clone();
            let sel = format!("policy-form-error={e}");
            form = form.child(
                field_msg("policy-form-error", &e, Some(false), cx)
                    .debug_selector(move || sel.clone()),
            );
        }
        let ours = p.source_root == "user" && p.bundle_name == USER_POLICIES_BUNDLE;
        let saving = self.policy_form.saving;
        let foot = if self.policy_form.confirming {
            let id = p.id.clone();
            foot(
                vec![
                    danger_btn("policy-remove-yes", true, saving, cx)
                        .debug_selector(|| "btn:policy-remove-yes".into())
                        .on_click(cx.guarded_listener(move |this, _, _, cx| {
                            this.delete_policy(id.clone(), cx)
                        }))
                        .child(button_label(
                            if resets { "Reset" } else { "Delete" },
                            12.,
                            weight::MEDIUM,
                        ))
                        .into_any_element(),
                    tbtn_label("policy-remove-no", "Cancel", false, cx)
                        .debug_selector(|| "btn:policy-remove-no".into())
                        .on_click(cx.guarded_listener(|this, _, _, cx| {
                            this.policy_form.confirming = false;
                            cx.notify();
                        }))
                        .into_any_element(),
                ],
                Some(
                    text(match resets {
                        true => format!("Reset {} to its defaults?", p.name),
                        false => format!("Delete {}?", self.policy_form.was.name),
                    })
                    .size(12.5)
                    .color(t.coral)
                    .into_any_element(),
                ),
            )
        } else {
            let left = ours.then(|| {
                let label = if resets {
                    "Reset to defaults"
                } else {
                    "Delete"
                };
                tbtn_label("policy-remove", label, false, cx)
                    .debug_selector(move || format!("btn:{label}"))
                    .on_click(cx.guarded_listener(|this, _, _, cx| {
                        this.policy_form.confirming = true;
                        cx.notify();
                    }))
                    .into_any_element()
            });
            // Saving a shipped policy unchanged would mark it edited.
            let off = saving || p.name.is_empty() || p == self.policy_form.was;
            let label = if new { "Create policy" } else { "Save" };
            let go = go_button("policy-save", label, off, cx)
                .debug_selector(move || format!("btn:policy-save{}", if off { ":off" } else { "" }))
                .when(!off, |d| {
                    d.on_click(cx.guarded_listener(|this, _, _, cx| this.save_policy(cx)))
                });
            foot(
                vec![go.into_any_element(), cancel_button(cx).into_any_element()],
                left,
            )
        };
        Parts {
            title: match new {
                true => "New policy".to_owned(),
                false => format!("Edit {}", self.policy_form.was.name),
            },
            body: form,
            foot: Some(foot),
        }
    }

    fn save_policy(&mut self, cx: &mut Context<Self>) {
        let Some(mut p) = self.policy_draft(cx) else {
            return;
        };
        p.hint = policy_hint(&p);
        let svc = self.vcx.services.clone();
        self.policy_call(
            async move { svc.bundle.save_policy(&p).await.map(|_| ()) },
            cx,
        );
    }

    fn delete_policy(&mut self, id: String, cx: &mut Context<Self>) {
        let svc = self.vcx.services.clone();
        self.policy_call(async move { svc.bundle.delete_policy(&id).await }, cx);
    }

    fn policy_call(
        &mut self,
        call: impl Future<Output = recur_services::Result<()>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.policy_form.error.clear();
        self.policy_form.saving = true;
        cx.spawn(async move |this, cx| {
            let r = call.await;
            let _ = this.update(cx, |this, cx| {
                this.policy_form.saving = false;
                match r {
                    Ok(()) => {
                        this.drop_form(Form::Policy, cx);
                        let g = this.fx.bump("section");
                        this.load_loops(g, cx);
                        // Open workspaces reload their pickers on it.
                        this.vcx.state.update(cx, |s, cx| {
                            s.bundles_epoch += 1;
                            cx.notify();
                        });
                    }
                    Err(e) => this.policy_form.error = e.message,
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// Removing a copy of it brings a policy from another bundle back.
fn resets(id: &str) -> bool {
    !id.starts_with(recur_bundles::USER_POLICY_PREFIX)
}

fn is_shipped(id: &str) -> bool {
    fallback_policies().iter().any(|p| p.id == id)
}
