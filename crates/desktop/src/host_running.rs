//! What a launch shows while `recur-host` owns the data dir: one of them may, and the host has no
//! window to hand the launch to.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui_kit::{
    App, AppContext as _, Bounds, Context, FocusHandle, InteractiveElement, IntoElement,
    KeyBinding, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};
use recur_platform::openipc::{self, HostRequest, Request};
use recur_ui::Theme;
use recur_ui::fonts::weight;
use recur_ui::guard::Guarded;
use recur_ui::style::{Tbtn, TbtnSize, button_label, focus_ring, is_focus_visible, tbtn};
use recur_ui::text::{TextStyled, text};
use recur_ui::theme::ThemeId;
use recur_view_core::{LOCAL_STORAGE_FILE, LocalStorage, prefs};

/// The host ends its agents and terminals before it lets go of the data dir.
const STOP_TIMEOUT: Duration = Duration::from_secs(45);

/// Shows the window until a choice is made; a chosen open starts this binary again.
pub fn show(data_dir: PathBuf, args: Vec<String>) {
    let app = gpui_kit::application().with_assets(recur_ui::Assets);
    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        recur_ui::init(cx);
        cx.bind_keys([KeyBinding::new("cmd-q", gpui_kit::NoAction, None)]);
        let storage = LocalStorage::open(data_dir.join(LOCAL_STORAGE_FILE));
        let theme = prefs::load_appearance(&storage).theme;
        Theme::set(ThemeId::from_key(&theme), cx);
        let opened = cx.open_window(window_options(cx), |window, cx| {
            let view = cx.new(|cx| HostRunning::new(data_dir, args, window, cx));
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        });
        if let Err(e) = opened {
            crate::fatal(format!("open window: {e}"));
        }
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);
    });
}

fn window_options(cx: &App) -> WindowOptions {
    let sz = size(px(460.), px(236.));
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, sz, cx))),
        titlebar: Some(TitlebarOptions {
            title: Some("Recur".into()),
            ..Default::default()
        }),
        is_resizable: false,
        is_minimizable: false,
        app_id: Some(recur_platform::identity::LINUX_APP_ID.to_string()),
        ..Default::default()
    }
}

/// Ends the host and waits until the data dir is free.
pub fn stop_host(data_dir: &Path) -> Result<(), String> {
    let req = Request {
        host: Some(HostRequest::Stop { if_idle: false }),
        ..Request::default()
    };
    let res = openipc::call(&openipc::sock_path(data_dir), &req).map_err(|e| e.to_string())?;
    if !res.ok {
        return Err(res.error);
    }
    let until = Instant::now() + STOP_TIMEOUT;
    while openipc::try_lock_data_dir(data_dir).is_err() {
        if Instant::now() > until {
            return Err("The host is still stopping. Try again in a moment.".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub struct HostRunning {
    data_dir: PathBuf,
    args: Vec<String>,
    stopping: bool,
    error: String,
    quit: FocusHandle,
    stop: FocusHandle,
}

impl HostRunning {
    pub fn new(
        data_dir: PathBuf,
        args: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let quit = cx.focus_handle().tab_stop(true);
        window.focus(&quit, cx);
        Self {
            data_dir,
            args,
            stopping: false,
            error: String::new(),
            quit,
            stop: cx.focus_handle().tab_stop(true),
        }
    }

    fn stop_and_open(&mut self, cx: &mut Context<Self>) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.error.clear();
        cx.notify();
        let dir = self.data_dir.clone();
        let args = self.args.clone();
        let stop = cx.background_spawn(async move {
            stop_host(&dir)?;
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let started = std::process::Command::new(exe).args(args).spawn();
            started.map(|_| ()).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let res = stop.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => cx.quit(),
                Err(e) => {
                    this.stopping = false;
                    this.error = e;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl HostRunning {
    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = Theme::of(cx).tokens;
        let button = |id: &'static str,
                      label: &'static str,
                      kind: Tbtn,
                      focus: &FocusHandle,
                      window: &Window,
                      cx: &App| {
            let ring = is_focus_visible(focus, window);
            let mut b = tbtn(id, kind, TbtnSize::BASE, None, cx)
                .relative()
                .track_focus(focus)
                .aria_label(label)
                .child(button_label(label, 12., weight::MEDIUM));
            if ring {
                b = b.child(focus_ring(6., 1., cx));
            }
            b
        };
        let stop = button(
            "host-stop",
            if self.stopping {
                "Stopping the host…"
            } else {
                "Stop the host and open"
            },
            Tbtn::Default,
            &self.stop,
            window,
            cx,
        )
        .on_click(cx.guarded_listener(|this, _, _, cx| this.stop_and_open(cx)));
        let quit = button("host-quit", "Quit", Tbtn::Solid, &self.quit, window, cx)
            .on_click(|_, _, cx| cx.quit());
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                text("The Recur host is running on this machine")
                    .size(15.)
                    .weight(weight::SEMIBOLD)
                    .color(t.text),
            )
            .child(
                text("It has the same projects and chats as this app, so only one of them can run. Stopping it ends its agents and terminals and disconnects paired devices, and it does not start again by itself. To serve devices from the app instead, turn on Allow remote control in Settings > Machines.")
                    .size(12.5)
                    .leading(1.5)
                    .color(t.muted),
            );
        if !self.error.is_empty() {
            body = body.child(text(self.error.clone()).size(12.).color(t.coral));
        }
        recur_ui::style::window_root(
            recur_ui::style::body(cx)
                .id("host-running")
                .size_full()
                .flex()
                .flex_col()
                .justify_between()
                .p(px(20.))
                .bg(t.bg)
                .on_key_down(cx.guarded_listener(|_, ev: &KeyDownEvent, window, cx| {
                    match (ev.keystroke.key.as_str(), ev.keystroke.modifiers.platform) {
                        ("escape", false) | ("q" | "w", true) => cx.quit(),
                        ("tab", false) if ev.keystroke.modifiers.shift => window.focus_prev(cx),
                        ("tab", false) => window.focus_next(cx),
                        _ => {}
                    }
                }))
                .child(body)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(stop)
                        .child(quit),
                ),
        )
    }
}

impl Render for HostRunning {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}
