//! What a machine is like, and what installing there would change.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{DEFAULT_PORT, SshError, SshName};
use crate::artifact::Artifact;
use crate::shell;

/// What the release binaries are linked against (`build/linux/Dockerfile`).
const MIN_GLIBC: (u32, u32) = (2, 39);
/// Two versions, an archive and the database's copy.
const MIN_FREE: u64 = 500 << 20;

/// A `recur-host` or an app that runs there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub version: String,
    pub protocol: u32,
    /// Its listener, when it has one.
    pub port: Option<u16>,
    /// `recur-host`, not the desktop app.
    pub headless: bool,
    /// Agents that work now.
    pub running: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// `linux` or `darwin`, else what `uname` said.
    pub os: String,
    /// `amd64` or `arm64`, else what `uname` said.
    pub arch: String,
    /// The system's own name for itself.
    pub name: String,
    pub glibc: Option<(u32, u32)>,
    pub home: String,
    pub writable: bool,
    pub uid: u32,
    pub user: String,
    pub free: Option<u64>,
    pub systemd: bool,
    pub user_systemd: bool,
    pub linger: bool,
    pub launchd: bool,
    pub curl: bool,
    distro: Vec<String>,
    pub missing: Vec<Need>,
    pub data_dir: String,
    /// The version `~/.local/share/recur-host/current` runs.
    pub installed: Option<String>,
    /// The `recur` found there, its own or the app's or a package's.
    cli: Option<String>,
    /// What owns the data dir.
    pub host: Option<Host>,
    /// Something owns the data dir's socket and no `recur` there can ask it.
    pub unknown_owner: bool,
    ports: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Git,
    CaCertificates,
    JavaScriptCore,
    Ps,
    Tar,
    Gzip,
    Sha512,
}

impl Need {
    pub fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::CaCertificates => "CA certificates",
            Self::JavaScriptCore => "the JavaScriptCore library (WebKitGTK 6.0)",
            Self::Ps => "ps",
            Self::Tar => "tar",
            Self::Gzip => "gzip",
            Self::Sha512 => "sha512sum",
        }
    }

    fn package(self, manager: &str) -> &'static str {
        match (self, manager) {
            (Self::Git, _) => "git",
            (Self::CaCertificates, _) => "ca-certificates",
            (Self::JavaScriptCore, "apt") => "libjavascriptcoregtk-6.0-1",
            (Self::JavaScriptCore, "dnf") => "javascriptcoregtk6.0",
            (Self::JavaScriptCore, _) => "webkitgtk-6.0",
            (Self::Ps, "apt") => "procps",
            (Self::Ps, _) => "procps-ng",
            (Self::Tar, _) => "tar",
            (Self::Gzip, _) => "gzip",
            (Self::Sha512, _) => "coreutils",
        }
    }
}

/// The command that installs `needs`, run as root.
fn packages(distro: &[String], needs: &[Need]) -> Option<String> {
    let is = |ids: &[&str]| distro.iter().any(|d| ids.contains(&&**d));
    let (manager, command) = if is(&["debian", "ubuntu"]) {
        (
            "apt",
            "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends",
        )
    } else if is(&["fedora", "rhel", "centos"]) {
        ("dnf", "dnf install -y")
    } else if is(&["arch"]) {
        ("pacman", "pacman -S --needed --noconfirm")
    } else {
        return None;
    };
    let mut names: Vec<&str> = needs.iter().map(|n| n.package(manager)).collect();
    names.dedup();
    Some(format!("{command} {}", names.join(" ")))
}

/// One round trip that changes nothing.
pub async fn probe(ssh: &SshName) -> Result<Probe, SshError> {
    let ran = ssh
        .run(include_str!("probe.sh"), None, Duration::from_secs(60))
        .await?;
    Probe::read(&shell::said(&ran.text())).ok_or_else(|| {
        SshError::Unsupported(format!("no usable POSIX shell on {ssh} ({})", ran.said()))
    })
}

impl Probe {
    fn read(m: &BTreeMap<String, String>) -> Option<Self> {
        m.get("end")?;
        let text = |k: &str| m.get(k).cloned().unwrap_or_default();
        let yes = |k: &str| m.get(k).is_some_and(|v| v == "yes");
        let needs = [
            ("no-git", Need::Git),
            ("no-ca", Need::CaCertificates),
            ("no-jsc", Need::JavaScriptCore),
            ("no-ps", Need::Ps),
            ("no-tar", Need::Tar),
            ("no-gzip", Need::Gzip),
            ("no-sha", Need::Sha512),
        ];
        let status: Option<serde_json::Value> =
            m.get("status").and_then(|s| serde_json::from_str(s).ok());
        let host = status.map(|s| Host {
            version: s["app"].as_str().unwrap_or_default().to_owned(),
            protocol: s["protocol"].as_u64().unwrap_or_default() as u32,
            port: s["listen"].as_str().and_then(port),
            headless: s["headless"] == true,
            running: s["running"].as_i64().unwrap_or_default(),
        });
        Some(Self {
            os: match &*text("os") {
                "Linux" => "linux".into(),
                "Darwin" => "darwin".into(),
                other => other.to_owned(),
            },
            arch: match &*text("arch") {
                "x86_64" | "amd64" => "amd64".into(),
                "aarch64" | "arm64" => "arm64".into(),
                other => other.to_owned(),
            },
            name: text("name"),
            glibc: text("libc").strip_prefix("glibc ").and_then(|v| {
                let mut v = v.split('.').map(str::parse);
                Some((v.next()?.ok()?, v.next()?.ok()?))
            }),
            home: text("home"),
            writable: yes("writable"),
            uid: text("uid").parse().unwrap_or(u32::MAX),
            user: text("user"),
            free: free(&text("df")),
            systemd: yes("systemd"),
            user_systemd: yes("user-systemd"),
            linger: yes("linger"),
            launchd: yes("launchd"),
            curl: yes("curl"),
            distro: text("distro")
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            missing: needs
                .into_iter()
                .filter(|(k, _)| yes(k))
                .map(|(_, n)| n)
                .collect(),
            data_dir: text("data"),
            installed: m.get("version").filter(|v| !v.is_empty()).cloned(),
            cli: m.get("cli").cloned(),
            unknown_owner: yes("socket") && m.get("cli").is_none(),
            host,
            ports: listening(&text("ports")),
        })
    }

    /// As if this had installed `version` there.
    pub fn set_installed(&mut self, version: Option<&str>) {
        self.installed = version.map(str::to_owned);
        self.cli =
            version.map(|_| format!("{}/.local/share/recur-host/current/recur-cli", self.home));
    }

    /// `recur-host` there is the one this installs.
    pub fn ours(&self) -> bool {
        let root = format!("{}/.local/share/recur-host/", self.home);
        self.installed.is_some() && self.cli.as_ref().is_some_and(|c| c.starts_with(&root))
    }

    pub(super) fn cli(&self) -> Option<&str> {
        self.cli.as_deref()
    }
}

fn port(listen: &str) -> Option<u16> {
    listen.rsplit_once(':')?.1.parse().ok()
}

/// The available KB of `df -P`, before the column that is a percentage.
fn free(line: &str) -> Option<u64> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let i = words.iter().rposition(|w| w.ends_with('%'))?;
    Some(words.get(i.checked_sub(1)?)?.parse::<u64>().ok()? << 10)
}

/// The listening ports of `/proc/net/tcp` or `netstat -an` lines, joined by `;`.
fn listening(lines: &str) -> Vec<u16> {
    let one = |l: &str| {
        let words: Vec<&str> = l.split_whitespace().collect();
        if words.first()?.ends_with(':') {
            u16::from_str_radix(words.get(1)?.rsplit_once(':')?.1, 16).ok()
        } else {
            words.get(3)?.rsplit_once('.')?.1.parse().ok()
        }
    };
    lines.split(';').filter_map(one).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Install,
    Update {
        from: String,
    },
    /// The right version is installed and does not run.
    Start,
    /// A host that this device can talk to runs already.
    Pair,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Systemd,
    Launchd,
    /// A process of its own: it ends with the machine and nothing starts it again.
    Detached,
}

/// What [`super::install`] would do, for a person to agree to first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub action: Action,
    pub version: String,
    pub service: ServiceKind,
    /// Where the host listens, on that machine's loopback.
    pub port: u16,
    /// Every change on that machine, one sentence each.
    pub changes: Vec<String>,
    /// What to know that is no change.
    pub notes: Vec<String>,
    /// What is missing and the command that brings it. Nothing is installed while it is here.
    pub blocked: Option<String>,
    /// Run as root, which is who signs in there. Part of `changes`.
    pub(super) packages: Option<String>,
    pub(super) cli: Option<String>,
    pub(super) curl: bool,
}

const PAIRING: &str = "Pair this device. It gets the same access there as your ssh login.";

impl Plan {
    /// Names the device that is paired; `None` for a machine that is paired already.
    pub fn for_device(mut self, device: Option<&str>) -> Self {
        self.changes.retain(|c| c != PAIRING);
        if let Some(d) = device {
            let pairing = format!("Pair {d}. It gets the same access there as your ssh login.");
            self.changes.push(pairing);
        }
        self
    }
}

/// What installing `artifact` on the machine `p` would change. `detached` runs the host without a
/// service.
pub fn plan(p: &Probe, artifact: &Artifact, detached: bool) -> Result<Plan, SshError> {
    plan_for(p, &artifact.version, artifact.protocol, detached)
}

/// [`plan`], before there is an artifact of `version`.
pub fn plan_for(p: &Probe, version: &str, protocol: u32, detached: bool) -> Result<Plan, SshError> {
    let no = |m: String| Err(SshError::Unsupported(m));
    match (&*p.os, &*p.arch) {
        ("linux" | "darwin", "amd64" | "arm64") => {}
        (os @ ("linux" | "darwin"), arch) => {
            return no(format!("recur-host isn't available for {os} on {arch}"));
        }
        (os, _) => return no(format!("recur-host isn't available for {os}")),
    }
    if p.os == "linux" {
        let (major, minor) = MIN_GLIBC;
        match p.glibc {
            None => {
                return no(format!(
                    "{} has no glibc, and recur-host needs it",
                    named(p)
                ));
            }
            Some(v) if v < MIN_GLIBC => {
                return no(format!(
                    "{} has glibc {}.{}, but recur-host needs {major}.{minor} (Debian 13, Ubuntu 24.04, Fedora 40 or newer)",
                    named(p),
                    v.0,
                    v.1
                ));
            }
            Some(_) => {}
        }
    }
    if p.home.is_empty() || !p.home.starts_with('/') || !p.writable {
        return no(format!("the home directory {:?} isn't writable", p.home));
    }
    let mut plan = Plan {
        action: Action::Pair,
        version: version.to_owned(),
        service: service(p, detached),
        port: DEFAULT_PORT,
        changes: Vec::new(),
        notes: Vec::new(),
        blocked: None,
        packages: None,
        cli: p.cli().map(str::to_owned),
        curl: p.curl,
    };
    let newer = |a: &str, b: &str| recur_platform::updater::is_newer(a, b);
    if let Some(h) = &p.host {
        if !h.headless {
            let Some(port) = h.port else {
                return no(
                    "the Recur app is running there with remote control off. Turn on Settings > Machines > Allow remote control in it, or quit it".into(),
                );
            };
            if h.protocol != protocol {
                return no(format!(
                    "the Recur app there is {}, which isn't compatible with {}. Update the older one",
                    h.version, version
                ));
            }
            plan.port = port;
            plan.changes.push(PAIRING.into());
            plan.notes.push(
                "The Recur app is already running there and serves this device directly.".into(),
            );
            return Ok(plan);
        }
        plan.port = h.port.unwrap_or(DEFAULT_PORT);
        let same = h.protocol == protocol;
        if !p.ours() {
            if !same {
                return no(format!(
                    "recur-host {} there wasn't installed by Recur over ssh. Update it the same way it was installed",
                    h.version
                ));
            }
            plan.changes.push(PAIRING.into());
            plan.notes.push(format!(
                "recur-host {} is already running there, installed outside Recur. Recur will use it as is.",
                h.version
            ));
            return Ok(plan);
        }
        if h.version == version || (same && newer(&h.version, version)) {
            plan.changes.push(PAIRING.into());
            return Ok(plan);
        }
        if newer(&h.version, version) {
            return no(format!(
                "recur-host there is {}, newer than {}. Update Recur here first",
                h.version, version
            ));
        }
        plan.action = Action::Update {
            from: h.version.clone(),
        };
        if h.running > 0 {
            plan.notes.push(format!(
                "{} agents are running there. The update waits for them to finish unless you force it.",
                h.running
            ));
        }
    } else if p.unknown_owner {
        return no(format!(
            "a Recur instance there is using {}, and there's no recur command to talk to it. Quit it first",
            p.data_dir
        ));
    } else {
        plan.action = match &p.installed {
            Some(v) if *v == version => Action::Start,
            Some(v) if newer(v, version) => {
                return no(format!(
                    "recur-host there is {v}, newer than {}. Update Recur here first",
                    version
                ));
            }
            Some(v) => Action::Update { from: v.clone() },
            None => Action::Install,
        };
        let taken: std::collections::HashSet<u16> = p.ports.iter().copied().collect();
        plan.port = match (DEFAULT_PORT..=u16::MAX).find(|n| !taken.contains(n)) {
            Some(n) => n,
            None => return no("no free port there".into()),
        };
        if plan.port != DEFAULT_PORT {
            plan.notes.push(format!(
                "Port {DEFAULT_PORT} is in use there, so the host listens on {}.",
                plan.port
            ));
        }
    }
    describe(p, &mut plan);
    plan.changes.push(PAIRING.into());
    Ok(plan)
}

fn named(p: &Probe) -> &str {
    match p.name.is_empty() {
        true => &p.os,
        false => &p.name,
    }
}

fn service(p: &Probe, detached: bool) -> ServiceKind {
    match &*p.os {
        _ if detached => ServiceKind::Detached,
        "darwin" if p.launchd => ServiceKind::Launchd,
        "linux" if p.user_systemd => ServiceKind::Systemd,
        _ => ServiceKind::Detached,
    }
}

fn describe(p: &Probe, plan: &mut Plan) {
    let root = format!("{}/.local/share/recur-host", p.home);
    if !p.missing.is_empty() {
        let names: Vec<&str> = p.missing.iter().map(|n| n.name()).collect();
        let names = names.join(", ");
        match packages(&p.distro, &p.missing) {
            Some(c) if p.uid == 0 => {
                plan.changes.push(format!("Install {names}: {c}"));
                plan.packages = Some(c);
            }
            Some(c) => {
                let c = format!("sudo sh -c '{c}'");
                plan.blocked = Some(format!("Missing {names}. Run there: {c}"));
            }
            None if p.os == "darwin" => {
                plan.blocked = Some(format!(
                    "Missing {names}. Run there: xcode-select --install"
                ));
            }
            None => plan.blocked = Some(format!("Install these there first: {names}")),
        }
    }
    if let Some(free) = p.free.filter(|f| *f < MIN_FREE) {
        plan.blocked = Some(format!(
            "Only {} MB free in {}; {} MB needed",
            free >> 20,
            p.home,
            MIN_FREE >> 20
        ));
    }
    let from = match &plan.action {
        Action::Update { from } => Some(from.clone()),
        _ => None,
    };
    if plan.action != Action::Start {
        plan.changes.push(format!(
            "Install recur-host {} in {root}/{} and make it the active version.",
            plan.version, plan.version
        ));
    }
    if let Some(from) = from {
        plan.changes.push(format!(
            "Stop recur-host {from}, keep it so you can roll back, and back up {}/recur.db next to it.",
            p.data_dir
        ));
    }
    let at = format!("listening on 127.0.0.1:{}", plan.port);
    plan.changes.push(match plan.service {
        ServiceKind::Systemd => format!(
            "Run it as a user service for {}, {at} (recur-host.service in ~/.config/systemd/user).",
            p.user
        ),
        ServiceKind::Launchd => format!(
            "Run it as a user service for {0} while {0} is logged in, {at} (build.recur.host in ~/Library/LaunchAgents).",
            p.user
        ),
        ServiceKind::Detached => format!("Run it as a standalone process, {at}."),
    });
    if plan.service == ServiceKind::Systemd && !p.linger {
        plan.changes.push(format!(
            "Let the user {} run services without a login (loginctl enable-linger). If that's not allowed, it runs as a standalone process until the machine restarts.",
            p.user
        ));
    }
    plan.notes.push(match plan.service {
        ServiceKind::Systemd => {
            "After the machine restarts, recur-host starts automatically and chats resume. Terminals and dev servers do not.".into()
        }
        ServiceKind::Launchd => format!(
            "After the machine restarts, recur-host starts when {} logs in and chats resume. Terminals and dev servers do not.",
            p.user
        ),
        ServiceKind::Detached => {
            "No service manager there, so recur-host won't start again after the machine restarts.".into()
        }
    });
    if plan.action == Action::Install {
        plan.changes
            .push(format!("Keep its data in {}.", p.data_dir));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn debian() -> Probe {
        Probe {
            os: "linux".into(),
            arch: "arm64".into(),
            name: "Debian GNU/Linux 13 (trixie)".into(),
            glibc: Some((2, 41)),
            home: "/home/me".into(),
            writable: true,
            uid: 1000,
            user: "me".into(),
            free: Some(10 << 30),
            systemd: true,
            user_systemd: true,
            distro: vec!["debian".into()],
            data_dir: "/home/me/.config/Recur".into(),
            ..Probe::default()
        }
    }

    fn artifact(version: &str) -> Artifact {
        Artifact::for_test(version, 1)
    }

    fn host(version: &str, protocol: u32, headless: bool) -> Host {
        Host {
            version: version.into(),
            protocol,
            port: Some(7391),
            headless,
            running: 0,
        }
    }

    fn installed(version: &str) -> Probe {
        Probe {
            installed: Some(version.into()),
            cli: Some("/home/me/.local/share/recur-host/current/recur-cli".into()),
            host: Some(host(version, 1, true)),
            ..debian()
        }
    }

    #[test]
    fn a_plan_lists_every_change() {
        let p = plan(&debian(), &artifact("1.2.3"), false).unwrap();
        assert_eq!(
            (&p.action, p.service),
            (&Action::Install, ServiceKind::Systemd)
        );
        let all = p.changes.join("\n");
        for part in [
            "/home/me/.local/share/recur-host/1.2.3",
            "recur-host.service",
            "enable-linger",
            "/home/me/.config/Recur",
            "Pair this device",
            "127.0.0.1:7391",
        ] {
            assert!(all.contains(part), "{part}: {all}");
        }
        assert!(p.blocked.is_none() && p.packages.is_none());

        let all = p.for_device(Some("laptop")).changes.join("\n");
        assert!(all.contains("Pair laptop.") && !all.contains("this device"));
        let p = plan(&debian(), &artifact("1.2.3"), true).unwrap();
        let paired = p.clone().for_device(None).changes;
        assert!(!paired.join("").contains("Pair"));
        assert!(p.notes.join("").contains("won't start again"));
        let mut lingering = debian();
        lingering.linger = true;
        let p = plan(&lingering, &artifact("1.2.3"), false).unwrap();
        assert!(!p.changes.join("").contains("linger"));
    }

    #[test]
    fn what_is_missing_names_the_command() {
        let missing = vec![Need::Git, Need::JavaScriptCore, Need::Ps];
        for (distro, want) in [
            (
                "debian",
                "install -y --no-install-recommends git libjavascriptcoregtk-6.0-1 procps",
            ),
            (
                "fedora",
                "dnf install -y git javascriptcoregtk6.0 procps-ng",
            ),
            (
                "arch",
                "pacman -S --needed --noconfirm git webkitgtk-6.0 procps-ng",
            ),
        ] {
            let mut probe = debian();
            probe.missing.clone_from(&missing);
            probe.distro = vec![distro.into()];
            let p = plan(&probe, &artifact("1.0.0"), false).unwrap();
            let blocked = p.blocked.unwrap();
            assert!(
                blocked.contains(want) && blocked.contains("sudo"),
                "{blocked}"
            );
            assert!(p.packages.is_none());
            probe.uid = 0;
            let p = plan(&probe, &artifact("1.0.0"), false).unwrap();
            assert!(p.blocked.is_none() && p.changes[0].contains(want));
        }
        let mut probe = debian();
        probe.missing = missing;
        probe.distro = vec!["slackware".into()];
        let p = plan(&probe, &artifact("1.0.0"), false).unwrap();
        assert!(p.blocked.unwrap().contains("JavaScriptCore"));
        let mut probe = debian();
        probe.free = Some(1 << 20);
        let p = plan(&probe, &artifact("1.0.0"), false).unwrap();
        assert!(p.blocked.unwrap().contains("Only 1 MB free"));
    }

    #[test]
    fn what_cannot_run_a_host_is_refused() {
        let refused = |f: &dyn Fn(&mut Probe)| {
            let mut p = debian();
            f(&mut p);
            plan(&p, &artifact("1.0.0"), false).unwrap_err().to_string()
        };
        assert!(refused(&|p| p.arch = "riscv64".into()).contains("riscv64"));
        assert!(refused(&|p| p.os = "FreeBSD".into()).contains("FreeBSD"));
        assert!(refused(&|p| p.glibc = None).contains("no glibc"));
        assert!(refused(&|p| p.glibc = Some((2, 36))).contains("2.36"));
        assert!(refused(&|p| p.writable = false).contains("isn't writable"));
        assert!(refused(&|p| p.unknown_owner = true).contains("Quit it"));
        let app = |port| {
            move |p: &mut Probe| {
                p.host = Some(Host {
                    port,
                    ..host("1.0.0", 1, false)
                });
            }
        };
        assert!(refused(&app(None)).contains("Allow remote control"));
        assert!(refused(&|p| p.host = Some(host("9.0.0", 2, false))).contains("Update the older"));
    }

    #[test]
    fn what_is_there_already_is_used() {
        let mut app = debian();
        app.host = Some(host("0.9.0", 1, false));
        let p = plan(&app, &artifact("1.0.0"), false).unwrap();
        assert_eq!((p.action, p.changes.len()), (Action::Pair, 1));

        let mut package = debian();
        package.cli = Some("/usr/bin/recur".into());
        package.host = Some(host("0.9.0", 1, true));
        let p = plan(&package, &artifact("1.0.0"), false).unwrap();
        assert_eq!(p.action, Action::Pair);
        package.host = Some(host("0.9.0", 2, true));
        assert!(plan(&package, &artifact("1.0.0"), false).is_err());

        let p = plan(&installed("1.0.0"), &artifact("1.0.0"), false).unwrap();
        assert_eq!(p.action, Action::Pair);
        // Newer and it talks to this one; newer and it does not.
        let p = plan(&installed("2.0.0"), &artifact("1.0.0"), false).unwrap();
        assert_eq!(p.action, Action::Pair);
        let mut newer = installed("2.0.0");
        newer.host = Some(host("2.0.0", 2, true));
        let e = plan(&newer, &artifact("1.0.0"), false).unwrap_err();
        assert!(e.to_string().contains("Update Recur here"));

        let mut old = installed("1.0.0");
        old.host.as_mut().unwrap().running = 2;
        let p = plan(&old, &artifact("1.1.0"), false).unwrap();
        assert_eq!(
            p.action,
            Action::Update {
                from: "1.0.0".into()
            }
        );
        assert!(p.notes[0].contains("2 agents"));
        let mut down = installed("1.0.0");
        down.host = None;
        let p = plan(&down, &artifact("1.0.0"), false).unwrap();
        assert_eq!(p.action, Action::Start);
    }

    #[test]
    fn a_taken_port_is_not_used() {
        let mut p = debian();
        p.ports = vec![22, 7391, 7392];
        assert_eq!(plan(&p, &artifact("1.0.0"), false).unwrap().port, 7393);
        p.ports = (0..=u16::MAX).rev().collect();
        assert!(plan(&p, &artifact("1.0.0"), false).is_err());
    }

    #[test]
    fn what_a_machine_says_is_read() {
        let m = shell::said(
            "RECUR:os=Linux\nRECUR:arch=x86_64\nRECUR:libc=glibc 2.41\nRECUR:home=/home/a b\n\
             RECUR:uid=1000\nRECUR:writable=yes\nRECUR:no-git=yes\n\
             RECUR:df=/dev/disk 1 a 1000 500 2048 20% /home/a b\n\
             RECUR:ports=   0: 0100007F:1CDF 00000000:0000 0A;   1: 0100007F:0016 0 0A;\n\
             RECUR:status={\"app\":\"1.2.3\",\"protocol\":1,\"listen\":\"127.0.0.1:7400\",\"headless\":true,\"running\":1}\n\
             RECUR:end=yes\n",
        );
        let p = Probe::read(&m).unwrap();
        assert_eq!(
            (&*p.os, &*p.arch, p.glibc),
            ("linux", "amd64", Some((2, 41)))
        );
        assert_eq!(
            (p.free, &p.missing[..]),
            (Some(2048 << 10), &[Need::Git][..])
        );
        assert_eq!(p.ports, [7391, 22]);
        let h = p.host.unwrap();
        assert_eq!((h.port, h.running, h.headless), (Some(7400), 1, true));
        assert_eq!(
            listening("tcp4  0  0  127.0.0.1.7391  *.*  LISTEN;tcp6 0 0 *.22 *.* LISTEN;"),
            [7391, 22]
        );
        // Half an answer is none.
        assert!(Probe::read(&shell::said("RECUR:os=Linux\n")).is_none());
    }
}
