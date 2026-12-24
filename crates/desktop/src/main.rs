//! The desktop app entry: own the data dir or hand the
//! launch to the running instance, tee the log, fix PATH, open the store, seed shipped bundles
//! and skills, start the runtime, open IPC, build the services and recover interrupted work
//! before any UI, start the boot work once events reach the desktop, then run the GPUI app and
//! tear down in order.
//!
//! The `fake` feature swaps in the typed service fakes over the e2e seed for UI work without a
//! backend.

// Unoptimized, the binary's `__eh_frame` passes the 16MB that ld's compact unwind table can
// point into, and ld warns that unwinding may be slower. Panics still unwind; the linker flags
// that would avoid it (`-no_compact_unwind`) break unwinding on arm64.
#![cfg_attr(debug_assertions, allow(linker_messages))]

mod host_running;
mod image_http;
mod macro_runtime;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::{App, AsyncApp};
use recur_platform::open_boot::{
    Claimed, IpcGate, OpenHub, apply_cold_opens, attach_open_ipc, claim_or_handoff, peel_open_args,
    revoke_open_ui, start_open_ipc,
};
use recur_platform::openipc::SettingsRequest;
use recur_platform::updater::{Host, RecurUpdater, UpdaterEvent, UserAction};
use recur_platform::{cliinstall, dock, notify, running_in_app_bundle};
use recur_remote::{ClientHooks, PassThrough, RemoteHost, Router, RouterOptions, ShippedDrivers};
use recur_services::boot::{self, Opened};
use recur_services::{AppEvent, AppServices, Services};
use recur_view_core::{LOCAL_STORAGE_FILE, LocalStorage, ViewRegistry};
use recur_view_observatory::lsp::problems;

/// Stamped at build time for release bundles.
const VERSION: &str = match option_env!("RECUR_VERSION") {
    Some(v) => v,
    None => "",
};
/// The signed release manifest.
const MANIFEST_URL: &str = match option_env!("RECUR_UPDATE_MANIFEST_URL") {
    Some(v) => v,
    None => "",
};

/// The services the app runs on: the engine-backed ones over `store`, recovered,
/// or the typed fakes under the `fake` feature.
#[cfg(not(feature = "fake"))]
fn backend(
    rt: &tokio::runtime::Runtime,
    store: recur_store::Store,
) -> (Services, Option<Arc<AppServices>>) {
    let svc = rt
        .block_on(AppServices::open(Arc::new(store)))
        .unwrap_or_else(|err| fatal(format!("resolve data dir: {err}")));
    svc.recover();
    (svc.services(), Some(svc))
}

#[cfg(feature = "fake")]
fn backend(
    _rt: &tokio::runtime::Runtime,
    _store: recur_store::Store,
) -> (Services, Option<Arc<AppServices>>) {
    let fake = recur_services::fake::Fake::fresh(Default::default());
    (fake.services(), None)
}

/// Every view crate registers its routes, overlays and keymaps here.
fn registry() -> ViewRegistry {
    let mut r = ViewRegistry::default();
    recur_view_chat::register(&mut r);
    recur_view_review::register(&mut r);
    recur_view_observatory::register(&mut r);
    recur_view_workspace::register(&mut r);
    recur_view_prs::register(&mut r);
    recur_view_settings::register(&mut r);
    recur_view_home::register(&mut r);
    recur_view_briefing::register(&mut r);
    recur_view_insights::register(&mut r);
    recur_view_projects::register(&mut r);
    recur_view_palettes::register(&mut r);
    r
}

/// Work posted to the GPUI main thread from other threads.
type MainJob = Box<dyn FnOnce(&mut App) + Send>;

/// The updater's host: events go to the UI as toasts, quit runs on the main thread.
struct UpdaterHost {
    services: Services,
    main: UnboundedSender<MainJob>,
}

impl Host for UpdaterHost {
    fn emit(&self, event: UpdaterEvent) {
        self.services.emit(AppEvent::Updater(event));
    }

    fn quit(&self) {
        let _ = self.main.unbounded_send(Box::new(|cx: &mut App| cx.quit()));
    }
}

fn fatal(msg: impl std::fmt::Display) -> ! {
    tracing::error!("{msg}");
    eprintln!("{msg}");
    std::process::exit(1);
}

fn main() {
    // The updater re-execs this binary as the swap helper while the instance lock is held.
    recur_platform::updater::handle_helper_mode();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cold_opens, _) = peel_open_args(&args);
    let data_dir = recur_store::paths::data_dir()
        .unwrap_or_else(|err| fatal(format!("resolve data dir: {err}")));

    // Own the data dir (flock + socket) before the store opens; a second owner would
    // re-recover in-flight loops.
    let mut inst = match claim_or_handoff(&data_dir, &cold_opens) {
        Ok(Claimed::Owner(inst)) => inst,
        Ok(Claimed::HandedOff) => return,
        Ok(Claimed::Headless) => return host_running::show(data_dir, args),
        Err(err) => fatal(err),
    };
    let gate = Arc::new(IpcGate::default());
    let hub: Arc<OpenHub<Opened>> = OpenHub::new();

    let _log = boot::process(&data_dir);
    std::thread::spawn(recur_ui::file_icons::prewarm);

    let store = recur_store::Store::new().unwrap_or_else(|err| fatal(format!("open store: {err}")));

    boot::shipped(&data_dir);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|err| fatal(format!("start runtime: {err}")));
    let ipc = start_open_ipc(rt.handle(), &mut inst, gate.clone(), hub.clone());

    let (services, real) = backend(&rt, store);
    let open_path = {
        let (services, handle) = (services.clone(), rt.handle().clone());
        move |p: &str| {
            handle
                .block_on(services.workspaces.open_path(p))
                .map(Opened)
                .map_err(|err| err.to_string())
        }
    };
    let settings_ipc = {
        let (services, handle) = (services.clone(), rt.handle().clone());
        move |req: SettingsRequest| handle.block_on(boot::settings_request(&services, req))
    };
    let hooks: Arc<dyn ClientHooks> = match &real {
        Some(svc) => Arc::new(svc.clients()),
        None => Arc::new(PassThrough(services.clone())),
    };
    let remote = RemoteHost::open(services.clone(), hooks, &data_dir)
        .inspect_err(|err| tracing::error!("remote control: {err}"))
        .ok();
    // From here on `services` is every machine's; what serves this one keeps the local ones.
    let (router, mut services) = Router::start(
        services,
        rt.handle(),
        RouterOptions {
            data_dir: data_dir.clone(),
            tokens: Arc::new(recur_store::TokenVault::new(&data_dir, true)),
            machine_id: remote.as_ref().map(|r| r.devices().machine_id()),
            device_name: recur_remote::host_name(),
        },
    );
    let cache = data_dir.join("host-cache");
    router.serve_sandboxes(Arc::new(ShippedDrivers { cache }));
    if let Some(svc) = &real {
        router.run_sandbox_agents(svc.engine().clone());
    }
    if let Some(remote) = &remote {
        {
            let _enter = rt.enter();
            remote.serve_all(&router);
        }
        rt.spawn(remote.clone().follow_settings());
        services.this_machine = remote.clone();
    }
    let host_ipc = {
        let (remote, handle) = (remote.clone(), rt.handle().clone());
        move |req| match &remote {
            Some(r) => handle.block_on(r.request(req)),
            None => Err("remote control could not start; see recur.log".to_string()),
        }
    };
    attach_open_ipc(
        &gate,
        hub.clone(),
        open_path.clone(),
        settings_ipc,
        host_ipc,
    );
    apply_cold_opens(&hub, &cold_opens, open_path);

    let (main_tx, mut main_rx) = unbounded::<MainJob>();
    let updater = {
        let _enter = rt.enter();
        RecurUpdater::install(
            VERSION,
            MANIFEST_URL,
            Arc::new(UpdaterHost {
                services: services.clone(),
                main: main_tx.clone(),
            }),
        )
    }
    .map(Arc::new);

    // Backend events the desktop owns: UI readiness, OS notifications, the dock badge, and
    // the updater's UI-to-backend events.
    let dock_live = Arc::new(AtomicBool::new(false));
    rt.spawn({
        let (services, hub, dock_live, updater) = (
            services.clone(),
            hub.clone(),
            dock_live.clone(),
            updater.clone(),
        );
        let mut rx = services.subscribe();
        async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    AppEvent::AppReady => hub.ui_ready_now(),
                    AppEvent::Notify(n) => {
                        tokio::task::spawn_blocking(move || {
                            notify::send_os_notification(&n.title, &n.body, &n.target)
                        });
                    }
                    AppEvent::InboxUpdated(_)
                    | AppEvent::AttentionUpdated(_)
                    | AppEvent::MachinesChanged(_) => {
                        if dock_live.load(Ordering::SeqCst)
                            && let Ok(c) = services.workspaces.attention_counts().await
                        {
                            tokio::task::spawn_blocking(move || dock::sync_badge(c.dock));
                        }
                    }
                    AppEvent::UpdaterCheck => {
                        if let Some(u) = &updater {
                            u.check_now();
                        }
                    }
                    AppEvent::UpdaterUserRestart => {
                        if let Some(u) = &updater {
                            u.user_action(UserAction::Restart);
                        }
                    }
                    _ => {}
                }
            }
        }
    });

    // The git and Cursor bridge checks, scheduled prompts, auto-resume, the PR sweep and the
    // usage poller, once the subscriber above forwards their notifications.
    if let Some(svc) = &real {
        rt.block_on(svc.start());
    }
    // Production .app only: symlink the bundled CLI onto PATH (D-cli-install).
    rt.spawn_blocking(cliinstall::install_bundled_cli);

    let native_title_bar = cfg!(target_os = "linux")
        && rt
            .block_on(services.settings.get_settings())
            .is_ok_and(|s| s.use_native_title_bar);
    let app = gpui_kit::application().with_assets(recur_ui::Assets);
    {
        let main_tx = main_tx.clone();
        app.on_reopen(move |_| {
            let _ = main_tx.unbounded_send(Box::new(|cx: &mut App| bring_forward(cx)));
        });
    }
    let ipc = Rc::new(RefCell::new(Some(ipc)));
    // The runtime outlives the launch callback, which GPUI drops once it has run.
    let rt_handle = rt.handle().clone();
    app.run(move |cx: &mut App| {
        let rt = rt_handle;
        cx.set_http_client(Arc::new(image_http::ImageHttp::new(rt.clone())));
        let registry = registry();
        recur_app::init(&registry, cx);
        recur_ui::widgets::scrollbar::watch_system_style(cx);
        let storage = LocalStorage::open(data_dir.join(LOCAL_STORAGE_FILE));
        let main = recur_app::MainWindow {
            services: services.clone(),
            storage,
            data_dir: Some(data_dir.clone()),
            registry,
            shell: recur_app::ShellOptions {
                updates: updater.is_some(),
                conductor_import: real.as_ref().is_some_and(|s| s.conductor_db().is_some()),
                native_title_bar,
                on_window_active: real.clone().map(|svc| {
                    let machines = services.machines.clone();
                    Rc::new(move |active: bool| {
                        svc.set_app_focused(active);
                        machines.set_app_focused(active);
                    }) as Rc<dyn Fn(bool)>
                }),
                ..Default::default()
            },
        };
        let (window, state) = recur_app::open_main_window(main, cx)
            .unwrap_or_else(|err| fatal(format!("open window: {err}")));
        if let Some(svc) = &real {
            svc.clients().register_window();
        }
        let macros = macro_runtime::MacroRuntime::new(rt.clone());
        state.update(cx, |s, _| {
            s.set_drop_hook(Rc::new(|files: &[String]| {
                for f in files {
                    recur_code::allow_external_path(f);
                }
            }));
            s.set_macro_runner(Some(macros.macro_runner()));
        });
        // The runner has no `App`, so it reads a snapshot of the editor's problem store, sorted
        // only when a macro asks.
        let problems: Rc<RefCell<problems::LspProblems>> = Rc::default();
        cx.observe_global::<problems::LspProblems>({
            let problems = problems.clone();
            move |cx| *problems.borrow_mut() = cx.global::<problems::LspProblems>().clone()
        })
        .detach();
        let diagnostics: macro_runtime::Diagnostics = Rc::new(move |ws| {
            problems::problems_for_workspace(&problems.borrow().all(), ws)
                .iter()
                .map(problems::problem_args)
                .collect()
        });
        recur_view_chat::prompt_actions::PromptCatalog::set_runners(
            Some(macros.prompt_runner()),
            Some(macros.complete_runner(diagnostics)),
            cx,
        );

        // Jobs from other threads (focus for a handoff, updater quit) run here.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(job) = main_rx.next().await {
                cx.update(job);
            }
        })
        .detach();

        if let Some(svc) = &real {
            let (main_tx, services) = (main_tx.clone(), services.clone());
            svc.set_browser_capture(Arc::new(move |mut req| -> recur_services::BrowserFuture {
                let (main_tx, services) = (main_tx.clone(), services.clone());
                Box::pin(async move {
                    req.blocked_ports = recur_view_observatory::server_ports(&services)
                        .await
                        .map_err(|e| e.message)?;
                    let (tx, rx) = futures::channel::oneshot::channel();
                    let _ = main_tx.unbounded_send(Box::new(move |cx: &mut App| {
                        let shots = recur_view_observatory::capture_browser(req, cx);
                        cx.spawn(async move |_| {
                            let _ = tx.send(shots.await);
                        })
                        .detach();
                    }));
                    rx.await
                        .unwrap_or_else(|_| Err(recur_services::BROWSER_UNAVAILABLE.into()))
                })
            }));
        }

        hub.set_hooks(
            Some({
                let services = services.clone();
                move |o: Opened| services.emit(AppEvent::AppOpen(o.0))
            }),
            Some({
                let main_tx = main_tx.clone();
                move |applied: Box<dyn FnOnce() + Send>| {
                    let _ = main_tx.unbounded_send(Box::new(move |cx: &mut App| {
                        bring_forward(cx);
                        applied();
                    }));
                }
            }),
        );
        hub.mark_app_live();

        // Notification clicks focus the window and route to the inbox target.
        if running_in_app_bundle() {
            if let Err(err) = notify::start() {
                tracing::warn!("notifications: {err}");
            }
            let (services, hub) = (services.clone(), hub.clone());
            notify::on_response(move |res| {
                let Ok(res) = res else { return };
                let hub = hub.clone();
                std::thread::spawn(move || hub.bring_forward());
                if !res.target().is_empty() {
                    services.emit(AppEvent::NotificationOpen(res.target().to_string()));
                }
            });
        }
        // After the run loop is live: notification and badge authorization, then the badge.
        rt.spawn({
            let (services, dock_live) = (services.clone(), dock_live.clone());
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                dock_live.store(true, Ordering::SeqCst);
                tokio::task::spawn_blocking(|| {
                    if running_in_app_bundle() && !notify::check_authorization().unwrap_or(false) {
                        let _ = notify::request_authorization();
                    }
                });
                if let Ok(c) = services.workspaces.attention_counts().await {
                    tokio::task::spawn_blocking(move || dock::sync_badge(c.dock));
                }
            }
        });

        // Closing the window: stop focus hooks and IPC admission, wait out an in-flight
        // focus, and flush the shell state before the window goes.
        {
            let (hub, gate, services, handle) =
                (hub.clone(), gate.clone(), services.clone(), rt.clone());
            let _ = window.update(cx, |_, window, cx| {
                window.on_window_should_close(cx, move |_, _| {
                    revoke_open_ui(&hub, &gate);
                    hub.wait_focus();
                    let _ = handle.block_on(services.shell.flush());
                    true
                });
            });
        }
        // The last window closing quits, as on macOS with
        // `ApplicationShouldTerminateAfterLastWindowClosed`.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        // Quit: drop the UI, stop accepting IPC and join in-flight opens, close remote
        // connections, then cancel and join
        // every loop and chat, persist terminals and stop language servers and the usage
        // poller before the store closes. The flock is released when the instance drops, after
        // the run loop.
        let (hub, gate, ipc, real, remote, handle) = (
            hub.clone(),
            gate.clone(),
            ipc.clone(),
            real.clone(),
            remote.clone(),
            rt.clone(),
        );
        cx.on_app_quit(move |_| {
            revoke_open_ui(&hub, &gate);
            if let Some(ipc) = ipc.borrow_mut().take() {
                ipc.stop();
            }
            if let Some(remote) = &remote {
                handle.block_on(remote.stop());
            }
            if let Some(svc) = &real {
                handle.block_on(svc.shutdown());
            }
            async {}
        })
        .detach();
    });
    drop(rt);
    drop(inst);
}

/// Un-minimise, show and focus the main window (`win.UnMinimise(); win.Show(); win.Focus()`).
fn bring_forward(cx: &mut App) {
    cx.activate(true);
    if let Some(w) = cx.windows().first() {
        let _ = w.update(cx, |_, window, _| window.activate_window());
    }
}
