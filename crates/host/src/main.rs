//! `recur-host`: the Recur backend without a window (`docs/remote.md`). `recur host` launches it
//! and talks to it over the data dir's socket; paired devices connect to its listener.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use recur_platform::open_boot::{IpcGate, OpenHub, attach_open_ipc, start_open_ipc};
use recur_platform::openipc::{HostRequest, Instance, IpcError, SettingsRequest};
use recur_remote::{
    APP_VERSION, Devices, RemoteHost, Router, RouterOptions, ShippedDrivers, default_listen,
};
use recur_services::boot::{self, Opened};
use recur_services::{AppServices, Services};
use recur_store::{Store, TokenVault};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str =
    "recur-host [--listen IP:PORT] [--allow-unencrypted] [--relay URL|off] [--provision FILE]";

#[derive(Debug, Default, PartialEq)]
struct Flags {
    listen: Option<SocketAddr>,
    allow_unencrypted: bool,
    /// The relay of phones on Recur's website, over the `remoteRelay` setting.
    relay: Option<String>,
    /// A sandbox's identity and its one device, taken into the data dir and deleted.
    provision: Option<PathBuf>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Flags, String> {
    let mut flags = Flags::default();
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => {
                let v = args.next().ok_or("--listen needs IP:PORT")?;
                flags.listen = Some(v.parse().map_err(|e| format!("--listen {v:?}: {e}"))?);
            }
            "--allow-unencrypted" => flags.allow_unencrypted = true,
            "--relay" => flags.relay = Some(args.next().ok_or("--relay needs URL or off")?),
            "--provision" => {
                flags.provision = Some(args.next().ok_or("--provision needs FILE")?.into());
            }
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    Ok(flags)
}

/// Returns once nothing worked here and nobody was connected for `quiet`: a sandbox whose Manager
/// is away stops by its host ending.
async fn unattended(services: &Services, remote: &RemoteHost, quiet: Duration) {
    const LOOK: Duration = Duration::from_secs(5);
    let mut since = Instant::now();
    loop {
        tokio::time::sleep(LOOK.min(quiet)).await;
        let busy = match services.saves.activity().await {
            Ok(a) => a.working || a.holding,
            Err(_) => true,
        };
        if busy || remote.connections().await > 0 {
            since = Instant::now();
        }
        if since.elapsed() >= quiet {
            return;
        }
    }
}

/// How long a sandbox's host stays with nothing to do; set by whoever made the sandbox.
fn idle_limit() -> Option<Duration> {
    let secs = std::env::var("RECUR_SANDBOX_IDLE").ok()?.parse().ok()?;
    Some(Duration::from_secs(secs))
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version") => {
            println!("{APP_VERSION}");
            return;
        }
        Some(recur_term::owner::FLAG) => {
            let dir = args.next().unwrap_or_default();
            std::process::exit(recur_term::owner::main(std::path::Path::new(&dir)));
        }
        _ => {}
    }
    if let Err(e) = parse(std::env::args().skip(1)).and_then(run) {
        tracing::error!("{e}");
        eprintln!("recur-host: {e}");
        std::process::exit(1);
    }
}

fn run(flags: Flags) -> Result<(), String> {
    let data_dir = recur_store::paths::data_dir().map_err(|e| format!("resolve data dir: {e}"))?;
    let mut inst = Instance::claim(&data_dir).map_err(|e| match e {
        IpcError::Held => format!(
            "Recur is already running on {}. The app can serve devices itself: `recur config set remoteControl true`",
            data_dir.display()
        ),
        e => e.to_string(),
    })?;
    // Transcripts and project environments are in it, and other users may be on this machine.
    if let Err(e) = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700)) {
        eprintln!("recur-host: {}: {e}", data_dir.display());
    }
    if let Some(file) = &flags.provision {
        Devices::provision(&data_dir, file)
            .map_err(|e| format!("--provision {}: {e}", file.display()))?;
    }
    let _log = boot::process(&data_dir);
    // Secrets stay in secrets.json: a keyring may be missing, or locked with nobody to unlock it.
    let store = Store::open(&recur_store::paths::db_path(&data_dir))
        .map_err(|e| format!("open store: {e}"))?;
    boot::shipped(&data_dir);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("start runtime: {e}"))?;
    let gate = Arc::new(IpcGate::default());
    let hub: Arc<OpenHub<Opened>> = OpenHub::new();
    let ipc = start_open_ipc(rt.handle(), &mut inst, gate.clone(), hub.clone());

    let svc = rt
        .block_on(AppServices::open(Arc::new(store)))
        .map_err(|e| format!("start services: {e}"))?;
    // Terminals outlive a restart or an update of this host.
    svc.keep_terminals(std::env::current_exe().ok());
    // Woken only to be read: what was cut short is left for a start that goes on with it.
    let quiet = std::env::var_os("RECUR_SANDBOX_QUIET").is_some();
    match quiet {
        true => svc.engine().recover_questions(),
        false => svc.recover(),
    }
    let services = svc.services();
    let remote = RemoteHost::open(services.clone(), Arc::new(svc.clients()), &data_dir)
        .map_err(|e| format!("remote devices: {e}"))?;
    // A sandbox's agents reach their models through its Manager, which has the logins.
    if flags.provision.is_some() {
        remote.sandbox_agents(svc.engine().clone());
    }
    if let Some(relay) = &flags.relay {
        remote.set_relay(relay);
    }

    // It manages the machines it has, for the apps and phones that use it.
    let (router, _) = Router::start(
        services.clone(),
        rt.handle(),
        RouterOptions {
            data_dir: data_dir.clone(),
            tokens: Arc::new(TokenVault::new(&data_dir, false)),
            machine_id: Some(remote.devices().machine_id()),
            device_name: recur_remote::host_name(),
        },
    );
    {
        let _enter = rt.enter();
        remote.serve_all(&router);
    }
    // A sandbox's own host makes none.
    if idle_limit().is_none() && flags.provision.is_none() {
        let cache = data_dir.join("host-cache");
        router.serve_sandboxes(Arc::new(ShippedDrivers { cache }));
        router.run_sandbox_agents(svc.engine().clone());
    }

    let open_path = {
        let (services, handle) = (services.clone(), rt.handle().clone());
        move |p: &str| {
            handle
                .block_on(services.workspaces.open_path(p))
                .map(Opened)
                .map_err(|e| e.to_string())
        }
    };
    let settings = {
        let (services, handle) = (services.clone(), rt.handle().clone());
        move |req: SettingsRequest| handle.block_on(boot::settings_request(&services, req))
    };
    let stop = Arc::new(tokio::sync::Notify::new());
    let host = {
        let (remote, handle, stop) = (remote.clone(), rt.handle().clone(), stop.clone());
        let engine = svc.engine().clone();
        move |req| match req {
            HostRequest::Stop { if_idle } => {
                let running = engine.governor().agents_running();
                if if_idle && running > 0 {
                    return Err(format!("{running} agents are working"));
                }
                stop.notify_one();
                Ok(true.into())
            }
            HostRequest::Status => handle.block_on(remote.request(req)).map(|mut s| {
                s["headless"] = true.into();
                s["running"] = engine.governor().agents_running().into();
                s
            }),
            req => handle.block_on(remote.request(req)),
        }
    };
    attach_open_ipc(&gate, hub, open_path, settings, host);

    let served = rt.block_on(async {
        if !quiet {
            svc.start().await;
        }
        let addr = remote
            .listen(
                flags.listen.unwrap_or_else(default_listen),
                flags.allow_unencrypted,
            )
            .await
            .map_err(|e| e.to_string())?;
        println!("Recur host listening on {addr}");
        let idle = async {
            match idle_limit() {
                Some(quiet) => unattended(&services, &remote, quiet).await,
                None => std::future::pending().await,
            }
        };
        let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
            () = stop.notified() => {}
            () = idle => tracing::info!("nothing to do here; ending"),
        }
        Ok(())
    });

    ipc.stop();
    rt.block_on(async {
        remote.stop().await;
        svc.shutdown().await;
    });
    drop(inst);
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags() {
        let p = |a: &[&str]| parse(a.iter().map(|s| (*s).to_owned()));
        assert_eq!(p(&[]), Ok(Flags::default()));
        assert_eq!(
            p(&["--listen", "100.64.0.1:9", "--allow-unencrypted"]),
            Ok(Flags {
                listen: Some("100.64.0.1:9".parse().unwrap()),
                allow_unencrypted: true,
                relay: None,
                provision: None,
            })
        );
        let provisioned = p(&["--provision", "/run/x"]).unwrap();
        assert_eq!(provisioned.provision, Some("/run/x".into()));
        assert_eq!(
            p(&["--relay", "off"]).unwrap().relay.as_deref(),
            Some("off")
        );
        assert!(p(&["--listen", "localhost"]).is_err());
        assert!(p(&["--what"]).is_err());
    }
}
