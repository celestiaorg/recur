//! Start ready: a project's sandboxes begin from a snapshot with its code and setup, at each
//! provider that keeps snapshots. It may cost there, so it is off until a person turns it on.

use std::time::Duration;

use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Window,
};
use recur_services::api::{SandboxPrepared, SandboxSettings};
use recur_ui::guard::Guarded;
use recur_ui::set::{Row, copy, ctrl, rows, tog};
use recur_ui::text::span;
use recur_ui::widgets::settings_group;

use super::ProjectView;

const IN_GROUP: recur_ui::set::RowsCtx = recur_ui::set::RowsCtx {
    sides: false,
    in_group: true,
    more: false,
};

/// How often it is asked again while a snapshot is being made.
const WATCH: Duration = Duration::from_secs(2);

impl ProjectView {
    /// Reads the Manager's sandboxes, and again while one of this project's is being made.
    fn read_sandboxes(&mut self, cx: &mut Context<Self>) {
        if self.sandboxes_reading {
            return;
        }
        self.sandboxes_reading = true;
        let manager = self.vcx.services.manager.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let set = manager.sandbox_settings().await.ok();
                let again = this.update(cx, |this, cx| {
                    let project = this.form.id.clone();
                    let busy = set.as_ref().is_some_and(|s| {
                        let mine = s.prepared.iter().filter(|p| p.project_id == project);
                        mine.into_iter().any(|p| !p.now.is_empty())
                    });
                    this.sandboxes = set;
                    this.sandboxes_reading = busy;
                    cx.notify();
                    busy
                });
                if !again.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(WATCH).await;
            }
        })
        .detach();
    }

    fn set_start_ready(&mut self, provider: String, on: bool, cx: &mut Context<Self>) {
        let manager = self.vcx.services.manager.clone();
        let project = self.form.id.clone();
        cx.spawn(async move |this, cx| {
            let done = match on {
                true => manager.prepare_sandbox(&provider, &project),
                false => manager.delete_prepared_sandbox(&provider, &project),
            };
            recur_view_core::call(cx, done, "Could not change that").await;
            let _ = this.update(cx, |this, cx| {
                this.sandboxes_reading = false;
                this.read_sandboxes(cx);
            });
        })
        .detach();
    }

    /// One switch a provider that keeps snapshots; nothing while there is no provider.
    pub(crate) fn start_ready_group(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_new(cx) {
            return None;
        }
        let Some(set) = self.sandboxes.clone() else {
            self.read_sandboxes(cx);
            return None;
        };
        if set.providers.is_empty() {
            return None;
        }
        let list = self.ready_rows(&set, cx);
        Some(
            settings_group("grp-start-ready", "Sandboxes start ready")
                .blurb("New sandboxes of this project begin from a snapshot with its code and the setup script done, made again when the base branch moves. The snapshot is kept at the provider, which may charge for it.")
                .child(rows(IN_GROUP, list, window, cx))
                .into_any_element(),
        )
    }

    fn ready_rows(&mut self, set: &SandboxSettings, cx: &mut Context<Self>) -> Vec<Row> {
        let project = self.form.id.clone();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let keeps = |id: &str| set.checks.get(id).is_some_and(|c| c.snapshots);
        let with: Vec<_> = set.providers.iter().filter(|p| keeps(&p.id)).collect();
        if with.is_empty() {
            return vec![Row::new().child(copy(
                "start-ready-none",
                "No provider keeps snapshots",
                Some(vec![span(
                    "Each sandbox starts from Recur’s image and runs the setup script first.",
                )]),
                cx,
            ))];
        }
        let mut out = Vec::new();
        for p in with {
            let now = set
                .prepared
                .iter()
                .find(|x| x.provider == p.id && x.project_id == project);
            let on = now.is_some();
            let said = now.map_or_else(
                || "Off: its sandboxes run the setup script when they start.".to_owned(),
                |x: &SandboxPrepared| x.line(ms),
            );
            let (id, name) = (p.id.clone(), p.name.clone());
            let sel = format!("start-ready:{name}={said}");
            out.push(
                Row::new()
                    .id(format!("start-ready:{name}"))
                    .child(
                        copy(
                            &format!("start-ready:{id}"),
                            name.clone(),
                            Some(vec![span(said)]),
                            cx,
                        )
                        .debug_selector(move || sel.clone()),
                    )
                    .child(
                        ctrl().child(
                            tog(
                                gpui_kit::SharedString::from(format!("tog-start-ready:{id}")),
                                format!("start ready on {name}"),
                                on,
                                false,
                                cx,
                            )
                            .on_click(cx.guarded_listener(
                                move |this, _, _, cx| this.set_start_ready(id.clone(), !on, cx),
                            )),
                        ),
                    ),
            );
        }
        out
    }
}
