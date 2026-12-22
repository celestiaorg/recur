//! Web Push to paired phones, from this host straight to the browsers' push services. A push says
//! that something needs the human and where to look, never what it is.

mod crypto;
mod endpoint;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use parking_lot::Mutex;
use recur_services::{AppEvent, Services};
use reqwest::StatusCode;
use reqwest::dns::Resolve as _;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::devices::{Devices, write_private};
use crypto::{Keys, Vapid};

/// How long the first event of a burst waits for the rest.
const BURST: Duration = Duration::from_secs(2);
const TTL_SECS: u32 = 4 * 3600;
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// One browser's push subscription, as `PushSubscription.toJSON()` has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Subscription {
    #[serde(default)]
    device: String,
    endpoint: String,
    p256dh: String,
    auth: String,
}

/// `push.json`, 0600.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    /// PKCS#8, base64url.
    vapid: String,
    subscriptions: Vec<Subscription>,
}

pub(crate) struct Push {
    path: PathBuf,
    stored: Mutex<Stored>,
    vapid: Vapid,
    http: reqwest::Client,
    /// Tests push to a fake service on loopback.
    anywhere: bool,
    host: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Permission,
    Question,
    Decision,
    Finished,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Self::Permission => "Permission needed",
            Self::Question => "An agent has a question",
            Self::Decision => "A workflow needs a decision",
            Self::Finished => "A chat finished",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Notice {
    kind: Kind,
    id: String,
    workspace: String,
    code: String,
}

/// What the service worker shows. `target` is `inbox` or `<workspace id>/<chat code>`.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Message {
    title: String,
    body: String,
    target: String,
    #[serde(skip)]
    urgent: bool,
}

/// Notices waiting for their burst to end.
#[derive(Default)]
struct Waiting(Vec<Notice>);

impl Waiting {
    fn add(&mut self, kind: Kind, id: &str, workspace: &str, code: &str) {
        self.0.retain(|n| n.id != id);
        self.0.push(Notice {
            kind,
            id: id.to_owned(),
            workspace: workspace.to_owned(),
            code: code.to_owned(),
        });
    }

    /// Adds what `ev` asks of the human, and drops what it settles.
    fn event(&mut self, ev: &AppEvent) {
        match ev {
            AppEvent::PermissionRequested(p) => {
                self.add(Kind::Permission, &p.id, &p.workspace_id, &p.agent_code);
            }
            AppEvent::PermissionResolved(p) => self.0.retain(|n| n.id != p.id),
            AppEvent::QuestionAsked(q) => {
                let q = &q.question;
                self.add(Kind::Question, &q.id, &q.workspace_id, &q.agent_code);
            }
            AppEvent::QuestionAnswered(q) => self.0.retain(|n| n.id != q.id),
            AppEvent::EscalationRaised(e) => {
                let e = &e.escalation;
                self.add(Kind::Decision, &e.id, &e.workspace_id, &e.agent_code);
            }
            AppEvent::EscalationResolved(e) => {
                let code = e.agent_code.as_deref();
                self.0.retain(|n| {
                    n.kind != Kind::Decision
                        || n.workspace != e.workspace_id
                        || code.is_some_and(|c| c != n.code)
                });
            }
            AppEvent::AttentionUpdated(a) if a.clear_all_unseen => {
                self.0.retain(|n| n.kind != Kind::Finished);
            }
            AppEvent::AttentionUpdated(a) if !a.workspace_id.is_empty() && !a.code.is_empty() => {
                let id = format!("{}/{}", a.workspace_id, a.code);
                if a.tab_unseen {
                    self.add(Kind::Finished, &id, &a.workspace_id, &a.code);
                } else {
                    self.0.retain(|n| n.id != id);
                }
            }
            _ => {}
        }
    }

    /// The burst as one message, without the chats a client is looking at. What waits for an
    /// answer goes first: that chat has not finished, and the others can wait.
    fn take(
        &mut self,
        place: impl Fn(&str) -> String,
        seen: impl Fn(&str, &str) -> bool,
    ) -> Option<Message> {
        let mut notices = std::mem::take(&mut self.0);
        notices.retain(|n| !seen(&n.workspace, &n.code));
        let urgent = notices.iter().any(|n| n.kind != Kind::Finished);
        if urgent {
            notices.retain(|n| n.kind != Kind::Finished);
        }
        let first = notices.first()?;
        let n = notices.len();
        Some(Message {
            title: match n {
                1 => first.kind.title().to_owned(),
                _ if urgent => format!("{n} things need you"),
                _ => format!("{n} chats finished"),
            },
            body: match notices
                .iter()
                .map(|n| place(&n.workspace))
                .collect::<Vec<_>>()
            {
                // One machine's, or several'.
                one if all_same(&one) => {
                    format!("On {}. Open Recur to see it.", one[0])
                }
                _ => "Open Recur to see them.".to_owned(),
            },
            target: if n == 1 && !urgent {
                format!("{}/{}", first.workspace, first.code)
            } else {
                "inbox".to_owned()
            },
            urgent,
        })
    }
}

fn all_same(places: &[String]) -> bool {
    places.iter().all(|p| Some(p) == places.first())
}

impl Push {
    /// Opens `push.json` in `data_dir`, making the VAPID key on first use. Subscriptions of
    /// devices that are gone are dropped.
    pub fn open(
        data_dir: &Path,
        devices: &Devices,
        host: &str,
        anywhere: bool,
    ) -> std::io::Result<Self> {
        let path = data_dir.join("push.json");
        let mut stored: Stored = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::default(),
            Err(e) => return Err(e),
        };
        let before = stored.subscriptions.len();
        stored.subscriptions.retain(|s| devices.exists(&s.device));
        let fresh = stored.vapid.is_empty();
        if fresh {
            let key = Vapid::generate().map_err(std::io::Error::other)?;
            stored.vapid = B64.encode(key);
        }
        if fresh || before != stored.subscriptions.len() {
            write_private(&path, &stored)?;
        }
        let key = B64.decode(&stored.vapid).unwrap_or_default();
        let vapid = Vapid::open(&key)
            .map_err(|_| std::io::Error::other(format!("{}: bad vapid key", path.display())))?;
        let http = recur_http::client(|b| {
            let b = b
                .timeout(SEND_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                // A proxy would resolve the name again, past the address check.
                .no_proxy();
            if anywhere {
                b
            } else {
                b.https_only(true).dns_resolver(endpoint::PublicOnly)
            }
        });
        Ok(Self {
            path,
            stored: Mutex::new(stored),
            vapid,
            http,
            anywhere,
            host: host.to_owned(),
        })
    }

    /// The name of the machine a workspace is on.
    fn place(&self, services: &Services, workspace: &str) -> String {
        let name = services.machines.place(workspace).and_then(|key| {
            let all = services.machines.list();
            all.into_iter().find(|m| m.key == key).map(|m| m.name)
        });
        name.unwrap_or_else(|| self.host.clone())
    }

    pub fn public_key(&self) -> String {
        self.vapid.public_key()
    }

    fn endpoint(&self, s: &str) -> Result<Url, &'static str> {
        if self.anywhere {
            return Url::parse(s).map_err(|_| "the push endpoint is not a URL");
        }
        endpoint::parse(s)
    }

    /// Sets the device's one subscription.
    pub async fn subscribe(
        &self,
        devices: &Devices,
        device: &str,
        mut sub: Subscription,
    ) -> Result<(), String> {
        let url = self.endpoint(&sub.endpoint)?;
        Keys::parse(&sub.p256dh, &sub.auth).ok_or("bad push keys")?;
        if !self.anywhere
            && let Some(url::Host::Domain(name)) = url.host()
        {
            let name = name.parse().map_err(|_| "bad push endpoint host")?;
            let _ = endpoint::PublicOnly
                .resolve(name)
                .await
                .map_err(|e| e.to_string())?;
        }
        device.clone_into(&mut sub.device);
        self.edit(|subs| {
            // Revoked while the name resolved.
            if devices.exists(device) {
                subs.retain(|s| s.device != device && s.endpoint != sub.endpoint);
                subs.push(sub);
            }
        })
        .map_err(|e| e.to_string())
    }

    pub fn unsubscribe(&self, device: &str) -> std::io::Result<()> {
        self.edit(|subs| subs.retain(|s| s.device != device))
    }

    fn edit(&self, f: impl FnOnce(&mut Vec<Subscription>)) -> std::io::Result<()> {
        let mut stored = self.stored.lock();
        let before = stored.subscriptions.clone();
        f(&mut stored.subscriptions);
        if stored.subscriptions == before {
            return Ok(());
        }
        let written = write_private(&self.path, &*stored);
        if written.is_err() {
            stored.subscriptions = before;
        }
        written
    }

    fn drop_where(&self, gone: impl Fn(&Subscription) -> bool) {
        if let Err(e) = self.edit(|subs| subs.retain(|s| !gone(s))) {
            tracing::warn!("push: {e}");
        }
    }

    /// Pushes what needs the human until `stop`.
    pub async fn run(
        self: Arc<Self>,
        services: Services,
        looking_at: impl Fn(&str, &str) -> bool,
        devices: Arc<Devices>,
        stop: CancellationToken,
    ) {
        let mut events = services.subscribe();
        let mut revoked = devices.revocations();
        // A device may have been revoked while nothing listened.
        self.drop_where(|s| !devices.exists(&s.device));
        let mut waiting = Waiting::default();
        let mut due: Option<Instant> = None;
        loop {
            let burst = async {
                match due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = stop.cancelled() => return,
                changed = revoked.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    self.drop_where(|s| !devices.exists(&s.device));
                }
                ev = events.recv() => {
                    let Some(ev) = ev else { return };
                    waiting.event(&ev);
                    due = match due {
                        _ if waiting.0.is_empty() => None,
                        None => Some(Instant::now() + BURST),
                        at => at,
                    };
                }
                () = burst => {
                    due = None;
                    let message = waiting.take(|w| self.place(&services, w), &looking_at);
                    if let Some(m) = message {
                        tokio::spawn(Arc::clone(&self).send(m));
                    }
                }
            }
        }
    }

    async fn send(self: Arc<Self>, message: Message) {
        let Ok(payload) = serde_json::to_vec(&message) else {
            return;
        };
        let subs = self.stored.lock().subscriptions.clone();
        futures::future::join_all(
            subs.iter()
                .map(|s| self.send_one(s, &payload, message.urgent)),
        )
        .await;
    }

    async fn send_one(&self, sub: &Subscription, payload: &[u8], urgent: bool) {
        let Ok(url) = self.endpoint(&sub.endpoint) else {
            return;
        };
        let origin = url.origin().ascii_serialization();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let Some(body) = Keys::parse(&sub.p256dh, &sub.auth)
            .and_then(|keys| crypto::encrypt(&keys, payload).ok())
        else {
            return;
        };
        let Ok(auth) = self.vapid.authorization(&origin, now) else {
            return;
        };
        let sent = self
            .http
            .post(url)
            .header("authorization", auth)
            .header("content-encoding", "aes128gcm")
            .header("content-type", "application/octet-stream")
            .header("ttl", TTL_SECS)
            .header("urgency", if urgent { "high" } else { "normal" })
            .body(body)
            .send()
            .await;
        match sent.map(|r| r.status()) {
            Ok(StatusCode::NOT_FOUND | StatusCode::GONE) => self.drop_where(|s| s == sub),
            Ok(s) if s.is_success() => {}
            Ok(s) => tracing::warn!("push: {origin} answered {s}"),
            // The endpoint's path is a capability, so it stays out of the log.
            Err(e) => tracing::warn!("push: {origin}: {}", e.without_url()),
        }
    }
}

#[cfg(test)]
pub(crate) use crypto::tests::Browser;

#[cfg(test)]
mod tests {
    use recur_domain::{AttentionCounts, PermissionRequest};
    use recur_services::events::{AttentionUpdated, PermissionResolved};

    use super::*;

    fn asked(id: &str, code: &str) -> AppEvent {
        AppEvent::PermissionRequested(PermissionRequest {
            id: id.into(),
            workspace_id: "W".into(),
            agent_code: code.into(),
            tool: "Bash".into(),
            input: "{\"command\":\"rm -rf secret\"}".into(),
            summary: "rm -rf secret".into(),
            ..Default::default()
        })
    }

    fn unseen(code: &str, on: bool) -> AppEvent {
        AppEvent::AttentionUpdated(AttentionUpdated {
            counts: AttentionCounts::default(),
            workspace_id: "W".into(),
            code: code.into(),
            tab_unseen: on,
            clear_all_unseen: false,
        })
    }

    fn burst(events: &[AppEvent]) -> Waiting {
        let mut w = Waiting::default();
        events.iter().for_each(|e| w.event(e));
        w
    }

    const NOBODY: fn(&str, &str) -> bool = |_, _| false;

    #[test]
    fn a_burst_is_one_message() {
        let m = burst(&[asked("1", "PA"), asked("1", "PA")])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        assert_eq!(
            (m.title.as_str(), m.target.as_str()),
            ("Permission needed", "inbox")
        );
        let m = burst(&[asked("1", "PA"), asked("2", "PA2"), unseen("PA3", true)])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        assert_eq!(m.title, "2 things need you");
        assert!(m.urgent);
        let m = burst(&[unseen("PA", true), unseen("PA2", true)])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        assert_eq!((m.title.as_str(), m.urgent), ("2 chats finished", false));
        let m = burst(&[unseen("PA", true)])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        assert_eq!(
            (m.title.as_str(), m.target.as_str()),
            ("A chat finished", "W/PA")
        );
    }

    #[test]
    fn a_chat_that_asks_has_not_finished() {
        let m = burst(&[asked("1", "PA"), unseen("PA", true)])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        assert_eq!(m.title, "Permission needed");
    }

    #[test]
    fn settled_and_seen_are_not_pushed() {
        let resolved = AppEvent::PermissionResolved(PermissionResolved {
            id: "1".into(),
            ..Default::default()
        });
        let mut w = burst(&[
            asked("1", "PA"),
            resolved,
            unseen("PA2", true),
            unseen("PA2", false),
        ]);
        assert_eq!(w.take(|_| "mini".into(), NOBODY), None);
        let mut w = burst(&[asked("1", "PA"), unseen("PA", true)]);
        assert_eq!(
            w.take(|_| "mini".into(), |ws, code| (ws, code) == ("W", "PA")),
            None
        );
        assert!(w.0.is_empty());
    }

    #[test]
    fn a_push_says_nothing_about_the_work() {
        let m = burst(&[asked("1", "PA")])
            .take(|_| "mini".into(), NOBODY)
            .unwrap();
        let json = serde_json::to_string(&m).unwrap();
        for leak in ["rm -rf", "secret", "Bash"] {
            assert!(!json.contains(leak), "{json}");
        }
    }

    /// A push service on loopback: answers `status` and hands over each request.
    async fn push_service(
        status: &'static str,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/send/secret", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let (head, len) = loop {
                    let mut chunk = [0; 4096];
                    let n = s.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8(buf.drain(..at + 4).collect()).unwrap();
                        let head = head.to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .unwrap()
                            .parse()
                            .unwrap();
                        break (head, len);
                    }
                };
                while buf.len() < len {
                    let mut chunk = [0; 4096];
                    let n = s.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                s.write_all(answer.as_bytes()).await.unwrap();
                let _ = tx.send((head, buf));
            }
        });
        (url, rx)
    }

    struct Host {
        dir: tempfile::TempDir,
        services: Services,
        devices: Arc<Devices>,
        push: Arc<Push>,
        device: String,
        stop: CancellationToken,
    }

    fn pair(devices: &Devices) -> String {
        use crate::devices::DeviceKind;
        let req = crate::protocol::PairRequest {
            code: devices.new_code(DeviceKind::Phone).unwrap(),
            name: "Phone".into(),
            kind: "phone".into(),
        };
        devices.pair(&req, "mini").unwrap().device
    }

    fn host() -> Host {
        use recur_services::fake::{Fake, Overrides};
        let dir = tempfile::tempdir().unwrap();
        let services = Fake::fresh(Overrides::default()).services();
        let devices = Arc::new(Devices::open(dir.path()).unwrap());
        let push = Arc::new(Push::open(dir.path(), &devices, "mini", true).unwrap());
        let stop = CancellationToken::new();
        tokio::spawn(Arc::clone(&push).run(
            services.clone(),
            |_: &str, _: &str| false,
            Arc::clone(&devices),
            stop.clone(),
        ));
        Host {
            device: pair(&devices),
            dir,
            services,
            devices,
            push,
            stop,
        }
    }

    fn sub(url: &str, b: &Browser) -> Subscription {
        Subscription {
            device: String::new(),
            endpoint: url.to_owned(),
            p256dh: b.p256dh(),
            auth: b.auth(),
        }
    }

    #[tokio::test]
    async fn a_burst_reaches_the_browser_once_encrypted() {
        let (url, mut got) = push_service("201 Created").await;
        let (h, b) = (host(), Browser::new());
        h.push
            .subscribe(&h.devices, &h.device, sub(&url, &b))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        h.services.emit(asked("1", "PA"));
        h.services.emit(asked("2", "PA2"));
        let (head, body) = tokio::time::timeout(Duration::from_secs(10), got.recv())
            .await
            .unwrap()
            .unwrap();
        for want in [
            "content-encoding: aes128gcm",
            "urgency: high",
            "ttl: 14400",
            "vapid t=",
        ] {
            assert!(head.contains(want), "{want}: {head}");
        }
        let sent: serde_json::Value = serde_json::from_slice(&b.decrypt(&body)).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "title": "2 things need you",
                "body": "On mini. Open Recur to see it.",
                "target": "inbox",
            })
        );
        tokio::time::sleep(BURST + Duration::from_millis(200)).await;
        assert!(got.try_recv().is_err());
        h.stop.cancel();
    }

    #[tokio::test]
    async fn gone_and_revoked_subscriptions_are_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        let (url, mut got) = push_service("410 Gone").await;
        let (h, b) = (host(), Browser::new());
        let subs = |p: &Push| p.stored.lock().subscriptions.len();
        h.push
            .subscribe(&h.devices, &h.device, sub(&url, &b))
            .await
            .unwrap();
        let file = h.dir.path().join("push.json");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let key = h.push.public_key();
        let again = Push::open(h.dir.path(), &h.devices, "mini", true).unwrap();
        assert_eq!((again.public_key(), subs(&again)), (key, 1));

        tokio::task::yield_now().await;
        h.services.emit(asked("1", "PA"));
        tokio::time::timeout(Duration::from_secs(10), got.recv())
            .await
            .unwrap()
            .unwrap();
        while subs(&h.push) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // A browser's newer subscription replaces its older one; a revoke removes it.
        h.push
            .subscribe(&h.devices, &h.device, sub(&url, &b))
            .await
            .unwrap();
        h.push
            .subscribe(&h.devices, &h.device, sub(&format!("{url}2"), &b))
            .await
            .unwrap();
        assert_eq!(subs(&h.push), 1);
        h.devices.revoke(&h.device).unwrap();
        while subs(&h.push) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A call that was still running when the device went.
        let late = sub(&url, &b);
        let _ = h.push.subscribe(&h.devices, &h.device, late).await;
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&url));
    }

    #[tokio::test]
    async fn a_phone_cannot_aim_the_host_at_its_own_network() {
        let dir = tempfile::tempdir().unwrap();
        let devices = Devices::open(dir.path()).unwrap();
        let push = Push::open(dir.path(), &devices, "mini", false).unwrap();
        let b = Browser::new();
        for url in [
            "https://localhost/x",
            "https://127.0.0.1/x",
            "http://push.test/x",
        ] {
            assert!(
                push.subscribe(&devices, "d", sub(url, &b)).await.is_err(),
                "{url}"
            );
        }
        // The check also holds when the name resolves differently later.
        let e = push
            .http
            .post("https://localhost/x")
            .send()
            .await
            .unwrap_err();
        assert!(format!("{e:?}").contains(endpoint::NOT_PUBLIC), "{e:?}");
    }
}
