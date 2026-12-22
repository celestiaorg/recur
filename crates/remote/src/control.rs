//! One process's remote host: its devices, the listener when it is on, and what `recur host`
//! asks over the local socket. `recur-host` and the desktop app both hold one.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use recur_domain::Settings;
use recur_platform::openipc::HostRequest;
use recur_platform::pairing;
use recur_services::machines::{
    HostStatus, MachineState, MachinesService as _, PairedDevice, PairingCode, ThisMachine,
};
use recur_services::{AppEvent, Error, Services};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::devices::{CODE_TTL, DeviceKind, Devices, now_ms};
use crate::hooks::ClientHooks;
use crate::listen::DEFAULT_PORT;
use crate::protocol::{APP_VERSION, PROTOCOL};
use crate::router::Router;
use crate::server::{BoxAgents, Limits, Options, Relay, Server};

mod dial;

pub struct RemoteHost {
    /// Serves clients every machine it has, once there is one.
    router: OnceLock<Arc<Router>>,
    /// A sandbox's engine and model tunnel.
    agents: OnceLock<BoxAgents>,
    /// `recur-host --relay`, over `remoteRelay`.
    relay: OnceLock<String>,
    services: Services,
    hooks: Arc<dyn ClientHooks>,
    devices: Arc<Devices>,
    data_dir: PathBuf,
    name: String,
    server: Mutex<Option<Running>>,
    /// Why the settings' listener is not up.
    error: parking_lot::Mutex<Option<String>>,
}

struct Running {
    /// What was asked for; the server's own address differs when the port is 0.
    listen: SocketAddr,
    relay: Option<Relay>,
    server: Server,
}

pub fn default_listen() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, DEFAULT_PORT).into()
}

impl RemoteHost {
    /// Nothing listens until [`RemoteHost::listen`] or [`RemoteHost::apply`].
    pub fn open(
        services: Services,
        hooks: Arc<dyn ClientHooks>,
        data_dir: &Path,
    ) -> std::io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            router: OnceLock::new(),
            agents: OnceLock::new(),
            relay: OnceLock::new(),
            services,
            hooks,
            devices: Arc::new(Devices::open(data_dir)?),
            data_dir: data_dir.to_owned(),
            name: host_name(),
            server: Mutex::default(),
            error: parking_lot::Mutex::default(),
        }))
    }

    pub fn devices(&self) -> &Devices {
        &self.devices
    }

    /// Serves every machine `router` has too. Before anything listens.
    pub fn serve_all(self: &Arc<Self>, router: &Arc<Router>) {
        let devices = Arc::clone(&self.devices);
        router.set_paired(move |id| devices.exists(id));
        let mut revoked = self.devices.revocations();
        let all = Arc::clone(router);
        tokio::spawn(async move {
            while revoked.changed().await.is_ok() {
                all.revoked();
            }
        });
        tokio::spawn(dial::run(Arc::clone(self), Arc::clone(router)));
        let _ = self.router.set(Arc::clone(router));
    }

    /// This is a sandbox's host: its Manager signs the model requests of `engine`'s agents
    /// (`docs/places.md`, Sandboxes). Before anything listens.
    pub fn sandbox_agents(&self, engine: Arc<recur_engine::Engine>) {
        let agents = BoxAgents::new(Arc::clone(&engine), recur_runners::provision::MODEL_PORT);
        let away = agents.clone();
        engine.in_sandbox(Arc::new(move || away.away()));
        let _ = self.agents.set(agents);
    }

    fn options(
        &self,
        listen: Option<SocketAddr>,
        allow_unencrypted: bool,
        relay: Option<Relay>,
    ) -> Options {
        Options {
            relay,
            listen,
            allow_unencrypted,
            name: self.name.clone(),
            app: APP_VERSION.to_owned(),
            data_dir: self.data_dir.clone(),
            limits: Limits::default(),
            router: listen.and(self.router.get().cloned()),
            agents: self.agents.get().cloned(),
        }
    }

    /// Serves only a Manager that this machine dials.
    async fn for_manager(&self) -> std::io::Result<Server> {
        Server::start(
            self.services.clone(),
            Arc::clone(&self.devices),
            Arc::clone(&self.hooks),
            self.options(None, false, None),
        )
        .await
    }

    /// Serves `addr`, replacing what was served before.
    pub async fn listen(
        &self,
        addr: SocketAddr,
        allow_unencrypted: bool,
    ) -> std::io::Result<SocketAddr> {
        let relay = self.relay().await?;
        let mut server = self.server.lock().await;
        if let Some(r) = server.take_if(|r| r.listen != addr || r.relay != relay) {
            r.server.stop().await;
        }
        if let Some(r) = &*server {
            return Ok(r.server.addr());
        }
        let started = Server::start(
            self.services.clone(),
            Arc::clone(&self.devices),
            Arc::clone(&self.hooks),
            self.options(Some(addr), allow_unencrypted, relay.clone()),
        )
        .await?;
        let bound = started.addr();
        tracing::info!("remote: listening on http://{bound}");
        if let Some(p2p) = started.p2p() {
            tracing::info!("remote: phones reach node {}", p2p.id);
        }
        *server = Some(Running {
            listen: addr,
            relay,
            server: started,
        });
        Ok(bound)
    }

    /// Takes the relay from `relay` (an address or `off`) instead of `remoteRelay`. Before
    /// anything listens.
    pub fn set_relay(&self, relay: &str) {
        let _ = self.relay.set(relay.to_owned());
    }

    /// What `remoteRelay` says. A sandbox's host has no phones.
    async fn relay(&self) -> std::io::Result<Option<Relay>> {
        if self.agents.get().is_some() {
            return Ok(None);
        }
        let set = self.services.settings.get_settings().await;
        let set = set.map_err(|e| std::io::Error::other(e.message))?;
        let relay = self.relay.get().unwrap_or(&set.remote_relay);
        let token = Some(set.remote_relay_token.trim().to_owned()).filter(|t| !t.is_empty());
        // simplify: devices paired before the relay or its login changed hold the old ones in
        // their link, so they pair again; `welcome` could tell connected clients the new ones.
        match relay.trim() {
            "" => Ok(Some(Relay::N0)),
            "off" => Ok(None),
            url => recur_phone_link::relay_url(url)
                .map(|u| Some(Relay::At(u, token)))
                .map_err(|e| std::io::Error::other(format!("remoteRelay {e}"))),
        }
    }

    pub async fn stop(&self) {
        if let Some(r) = self.server.lock().await.take() {
            r.server.stop().await;
            tracing::info!("remote: stopped listening");
        }
    }

    /// The clients connected now.
    pub async fn connections(&self) -> usize {
        let server = self.server.lock().await;
        server.as_ref().map_or(0, |r| r.server.connections())
    }

    /// Applies the settings now and whenever `recur config` changes them.
    pub async fn follow_settings(self: Arc<Self>) {
        let mut events = self.services.subscribe();
        loop {
            match self.services.settings.get_settings().await {
                Ok(set) => self.apply(&set).await,
                Err(e) => tracing::error!("remote: {e}"),
            }
            loop {
                match events.recv().await {
                    Some(AppEvent::SettingsUpdated) => break,
                    Some(_) => {}
                    None => return,
                }
            }
        }
    }

    /// Follows `remoteControl`, `remoteListen` and `remoteRelay`. `RECUR_REMOTE_LISTEN` serves
    /// that address whatever they say, with no relay: a dev copy of the data dir has this
    /// machine's NodeId and would take its phones.
    pub async fn apply(&self, set: &Settings) {
        let forced = std::env::var("RECUR_REMOTE_LISTEN").ok();
        if forced.is_some() {
            self.set_relay("off");
        } else if !set.remote_control {
            *self.error.lock() = None;
            return self.stop().await;
        }
        let listen = match forced.as_deref().unwrap_or(&set.remote_listen).trim() {
            "" => Ok(default_listen()),
            s => s.parse().map_err(|e| format!("remoteListen {s:?}: {e}")),
        };
        let started = match listen {
            Ok(addr) => self
                .listen(addr, false)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => {
                self.stop().await;
                Err(e)
            }
        };
        if let Err(e) = &started {
            tracing::error!("remote: {e}");
        }
        *self.error.lock() = started.err();
    }

    /// The Manager this machine is offered to and how that is, for people.
    fn manager_status(&self) -> Option<Value> {
        let router = self.router.get()?;
        let manager = router.manager()?;
        let name = router
            .list()
            .into_iter()
            .find(|m| m.key == manager.key)?
            .name;
        let state = match manager.offered {
            _ if !manager.offer => "not offered".to_owned(),
            MachineState::Connected => "connected".to_owned(),
            MachineState::Connecting => "connecting".to_owned(),
            MachineState::Offline(e) | MachineState::Refused(e) => e,
        };
        Some(json!({ "name": name, "state": state }))
    }

    fn machines(&self) -> Result<&Arc<Router>, String> {
        let router = self.router.get();
        router.ok_or_else(|| "this machine has no router".to_owned())
    }

    /// Answers `recur host …`.
    pub async fn request(&self, req: HostRequest) -> Result<Value, String> {
        match req {
            HostRequest::Status => {
                let server = self.server.lock().await;
                Ok(json!({
                    "machine": self.devices.machine_id(),
                    "name": self.name,
                    "app": APP_VERSION,
                    "protocol": PROTOCOL,
                    "listen": server.as_ref().map(|r| r.server.addr().to_string()),
                    "connections": server.as_ref().map_or(0, |r| r.server.connections()),
                    "devices": self.devices.list().len(),
                    "manager": self.manager_status(),
                }))
            }
            HostRequest::Pair { kind } => {
                let kind = DeviceKind::parse(&kind).ok_or("kind is desktop or phone")?;
                let server = self.server.lock().await;
                let Some(r) = &*server else {
                    return Err(
                        "remote control is off; turn it on with `recur config set remoteControl true`"
                            .into(),
                    );
                };
                let p2p = r.server.p2p();
                let relay = r.relay.as_ref().and_then(Relay::url);
                let relay_token = r.relay.as_ref().and_then(Relay::token);
                Ok(json!({
                    "code": self.devices.new_code(kind)?,
                    "name": self.name,
                    "listen": r.server.addr().to_string(),
                    "node": p2p.map(|a| a.id.to_string()),
                    "relay": relay.map(ToString::to_string),
                    "relayToken": relay_token,
                }))
            }
            HostRequest::Devices => Ok(json!(
                self.devices
                    .list()
                    .iter()
                    .map(|d| json!({
                        "id": d.id,
                        "name": d.name,
                        "kind": d.kind,
                        "createdAt": d.created_at,
                        "lastSeen": d.last_seen,
                    }))
                    .collect::<Vec<_>>()
            )),
            HostRequest::Revoke { device } => match self.devices.revoke(&device) {
                Ok(true) => Ok(json!({ "revoked": device })),
                Ok(false) => Err(format!("no device {device:?}")),
                Err(e) => Err(e.to_string()),
            },
            HostRequest::Join { target, code } => {
                let set = self.machines()?.set_manager(&target, &code, true).await;
                let m = set.map_err(|e| e.message)?;
                Ok(json!({ "name": m.name }))
            }
            HostRequest::Leave => {
                let left = self.machines()?.leave_manager().await;
                left.map(|()| true.into()).map_err(|e| e.message)
            }
            HostRequest::PlanHost { ssh } => {
                let plan = self.machines()?.services().manager.plan_host(&ssh).await;
                Ok(json!(plan.map_err(|e| e.message)?))
            }
            HostRequest::AddHost {
                ssh,
                changes,
                force,
            } => {
                let manager = self.machines()?.services().manager;
                let started = manager.install_host(&ssh, &changes, force).await;
                started.map(|()| true.into()).map_err(|e| e.message)
            }
            HostRequest::HostJob { ssh } => {
                let jobs = self.machines()?.services().manager.host_jobs().await;
                let jobs = jobs.map_err(|e| e.message)?;
                let job = jobs.into_iter().find(|j| j.id == ssh);
                Ok(json!(job.unwrap_or_default()))
            }
            HostRequest::CancelHost { ssh } => {
                let manager = self.machines()?.services().manager;
                let ended = manager.cancel_host_job(&ssh).await;
                ended.map(|()| true.into()).map_err(|e| e.message)
            }
            HostRequest::Stop { .. } => Err("This is the app: quit it instead".into()),
        }
    }
}

#[async_trait]
impl ThisMachine for RemoteHost {
    async fn status(&self) -> Result<HostStatus, Error> {
        let server = self.server.lock().await;
        Ok(HostStatus {
            name: self.name.clone(),
            app: APP_VERSION.to_owned(),
            listen: server.as_ref().map(|r| r.server.addr().to_string()),
            error: self.error.lock().clone(),
            node: server
                .as_ref()
                .and_then(|r| r.server.p2p())
                .map(|a| a.id.to_string()),
            devices: self
                .devices
                .list()
                .into_iter()
                .map(|d| PairedDevice {
                    id: d.id,
                    name: d.name,
                    kind: d.kind.as_str().to_owned(),
                    last_seen: d.last_seen,
                })
                .collect(),
        })
    }

    async fn pair(&self, kind: &str, url: Option<&str>) -> Result<PairingCode, Error> {
        if let Some(u) = url {
            pairing::check_url(u).map_err(Error::new)?;
        }
        let expires_at = now_ms() + CODE_TTL.as_millis() as i64;
        let kind = kind.to_owned();
        let phone = kind == "phone";
        let v = self.request(HostRequest::Pair { kind }).await;
        let v = v.map_err(Error::new)?;
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        let (code, listen) = (text("code"), text("listen"));
        let (link, _) = pairing::link(phone, &code, &listen, url, pairing::Peer::of(&v));
        let qr = match link.as_deref().filter(|_| phone) {
            None => Vec::new(),
            Some(l) => {
                let qr = qrcodegen::QrCode::encode_text(l, qrcodegen::QrCodeEcc::Low)
                    .map_err(Error::from_display)?;
                let n = qr.size();
                (0..n)
                    .map(|y| (0..n).map(|x| qr.get_module(x, y)).collect())
                    .collect()
            }
        };
        Ok(PairingCode {
            code,
            link,
            expires_at,
            qr,
        })
    }

    async fn revoke(&self, device: &str) -> Result<(), Error> {
        let device = device.to_owned();
        let v = self.request(HostRequest::Revoke { device }).await;
        v.map(|_| ()).map_err(Error::new)
    }
}

/// What this machine is called elsewhere.
pub fn host_name() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|n| n.into_string().ok())
        .map(|n| n.trim_end_matches(".local").to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Recur host".to_owned())
}
