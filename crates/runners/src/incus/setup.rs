//! Setting Incus up on a server over ssh: what is there, and the root commands that would make it
//! ready, which run only after a person agreed to them. `install.sh` is every command there may be.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::shell;
use crate::ssh::{SshError, SshName};

const INSTALL: &str = include_str!("install.sh");

/// Where the manual steps are.
pub const MANUAL: &str = "https://linuxcontainers.org/incus/docs/main/installing/";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    pub user: String,
    pub uid: u32,
    /// `ID` and `ID_LIKE` of os-release.
    distro: Vec<String>,
    version: String,
    pub name: String,
    /// `incus --version`, when it is installed.
    pub incus: Option<String>,
    /// The user is in `incus-admin` in this login.
    pub admin: bool,
    /// `/etc/group` has it there, which a login that began before does not see.
    pub listed: bool,
    pub initialized: bool,
    pub kvm: bool,
    pub qemu: bool,
    /// Docker is installed, whose forwarding policy drops what it does not know.
    pub docker: bool,
    /// Recur's rules that let its networks forward past Docker's policy.
    pub forward: bool,
    /// `sudo` works without a password.
    pub sudo: bool,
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
        let distro = format!("{} {}", text("id"), text("like"));
        Some(Self {
            user: text("user"),
            uid: text("uid").parse().unwrap_or(u32::MAX),
            distro: distro.split_whitespace().map(str::to_owned).collect(),
            version: text("version"),
            name: text("name"),
            incus: m.get("incus").filter(|v| !v.is_empty()).cloned(),
            admin: yes("admin"),
            listed: yes("listed"),
            initialized: yes("initialized"),
            kvm: yes("kvm"),
            qemu: yes("qemu"),
            docker: yes("docker"),
            forward: yes("forward"),
            sudo: yes("sudo"),
        })
    }

    fn is(&self, id: &str) -> bool {
        self.distro.iter().any(|d| d == id)
    }

    /// `apt` or `dnf` where Recur installs Incus itself.
    fn manager(&self) -> Option<&'static str> {
        let at_least = |min: (u32, u32)| {
            let mut v = self
                .version
                .split('.')
                .map(|p| p.parse::<u32>().unwrap_or(0));
            (v.next().unwrap_or(0), v.next().unwrap_or(0)) >= min
        };
        if self.is("ubuntu") {
            at_least((24, 4)).then_some("apt")
        } else if self.is("debian") {
            at_least((13, 0)).then_some("apt")
        } else if self.is("fedora") {
            Some("dnf")
        } else {
            None
        }
    }
}

/// What setting Incus up there would do, for a person to agree to first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Setup {
    pub system: String,
    /// What was found, a line each: what, whether it is as Recur needs it, what it is.
    pub found: Vec<(String, bool, String)>,
    /// Run as root there, in this order, exactly as they are here. Empty when it is ready.
    pub commands: Vec<String>,
    /// `sudo` works without a password, so Recur can run them itself.
    pub sudo: bool,
    pub notes: Vec<String>,
    /// Why Recur cannot do it, and the manual steps.
    pub blocked: Option<String>,
}

/// The lines of a section of `install.sh`, for `user`.
fn section(name: &str, user: &str) -> Vec<String> {
    let mut lines = INSTALL.lines().skip_while(|l| *l != format!("## {name}"));
    lines.next();
    lines
        .take_while(|l| !l.starts_with("## "))
        .map(|l| l.replace("USER", user))
        .collect()
}

pub fn plan(p: &Probe) -> Setup {
    let system = match p.name.is_empty() {
        true => "an unknown Linux".to_owned(),
        false => p.name.clone(),
    };
    let user = &p.user;
    let mut s = Setup {
        system: system.clone(),
        sudo: p.sudo || p.uid == 0,
        ..Setup::default()
    };
    let mut found = |what: &str, ok: bool, it: String| s.found.push((what.into(), ok, it));
    let manager = p.manager();
    found("System", manager.is_some(), system.clone());
    found(
        "Incus",
        p.incus.is_some(),
        p.incus
            .as_ref()
            .map_or("not installed".into(), |v| format!("{v} installed")),
    );
    let admin = p.admin || p.uid == 0;
    found(
        "incus-admin",
        admin,
        match (admin, p.listed) {
            (true, _) => format!("{user} is a member"),
            (false, true) => format!("{user} was added after this ssh connection opened"),
            (false, false) => format!("{user} isn't a member"),
        },
    );
    let known = p.incus.is_some() && admin;
    found(
        "Initialized",
        p.initialized,
        match (p.initialized, known) {
            (true, _) => "storage pool set up".into(),
            (false, true) => "no storage pool yet".into(),
            (false, false) => "unknown until Incus is usable".into(),
        },
    );
    // Optional: containers need neither.
    found(
        "Virtual machines",
        true,
        match (p.kvm, p.qemu) {
            (true, true) => "KVM and QEMU available".into(),
            (true, false) => {
                "KVM available. Profiles that create VMs also need QEMU: install qemu-system there"
                    .into()
            }
            (false, _) => "no KVM, so sandboxes can only be containers".into(),
        },
    );
    if p.docker && !p.forward {
        found(
            "Docker",
            false,
            "its forwarding policy drops traffic from Recur's networks".into(),
        );
    }

    let Some(manager) = manager else {
        s.blocked = Some(format!(
            "Recur can set up Incus on Debian 13, Ubuntu 24.04 or newer, and Fedora, and this is {system}. Install Incus there following {MANUAL}, add the user with `sudo usermod -aG incus-admin {user}`, sign out and back in, run `incus admin init --minimal`, then Check again."
        ));
        return s;
    };
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if !plain(user) {
        s.blocked = Some(format!(
            "{user:?} isn't a user name Recur can safely use in a command."
        ));
        return s;
    }
    if p.incus.is_none() {
        s.commands.extend(section(manager, user));
    }
    if !admin && !p.listed {
        s.commands.extend(section("group", user));
    }
    if !p.initialized {
        s.commands.extend(section("init", user));
    }
    if p.docker && !p.forward {
        s.commands.extend(section("docker", user));
    }
    if !admin && p.listed {
        s.notes.push(format!(
            "{user} is in incus-admin, but Recur's ssh connection was opened before that. Your ssh config keeps connections open: close it with `ssh -O exit`, then Check again."
        ));
    }
    if !s.commands.is_empty() {
        if !admin {
            s.notes.push(format!(
                "incus-admin gives {user} root-equivalent control of the server: anyone who signs in as {user} can do anything there."
            ));
        }
        if !s.sudo {
            s.notes.push("sudo needs a password there, so Install opens a terminal to run these commands with sudo where you type it. Recur never sees the password.".into());
        }
    }
    s
}

impl Setup {
    /// What runs: the commands, ending at the first that fails.
    pub fn script(&self) -> String {
        let mut s = String::from("set -e\n");
        for c in &self.commands {
            s.push_str(c);
            s.push('\n');
        }
        s
    }

    /// The command a terminal of this machine runs, where sudo asks for the password.
    /// One line, as it is typed into a shell.
    pub fn terminal(&self, ssh: &SshName) -> String {
        let script = format!("set -e; {}", self.commands.join("; "));
        let remote = format!("sudo sh -xc {}", shell::quote(&script));
        format!("ssh -t {} {}", ssh.command(), shell::quote(&remote))
    }
}

/// Runs the plan's commands with `sudo -n` there. Changes nothing when `setup` is not what [`plan`]
/// says now.
pub async fn apply(ssh: &SshName, setup: &Setup) -> Result<Setup, SshError> {
    let now = plan(&probe(ssh).await?);
    if now.commands != setup.commands {
        return Err(SshError::Failed(
            "The server changed since you checked. Review the plan again.".into(),
        ));
    }
    if now.commands.is_empty() {
        return Ok(now);
    }
    if let Some(b) = now.blocked {
        return Err(SshError::Unsupported(b));
    }
    if !now.sudo {
        return Err(SshError::Failed(
            "sudo needs a password there. Run the commands in a terminal.".into(),
        ));
    }
    let script = format!("sudo -n sh -c {} 2>&1", shell::quote(&now.script()));
    let ran = ssh.run(&script, None, Duration::from_secs(1200)).await?;
    if ran.code != Some(0) {
        let text = ran.text();
        let last: Vec<&str> = text.lines().rev().take(8).collect();
        let last: Vec<&str> = last.into_iter().rev().collect();
        return Err(SshError::Failed(format!(
            "Incus setup failed: {}",
            last.join("\n")
        )));
    }
    Ok(plan(&probe(ssh).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(text: &str) -> Probe {
        Probe::read(&shell::said(text)).unwrap()
    }

    const DEBIAN: &str = "RECUR:user=me\nRECUR:uid=1000\nRECUR:id=debian\nRECUR:version=13\nRECUR:name=Debian GNU/Linux 13 (trixie)\nRECUR:end=yes\n";
    const UBUNTU: &str = "RECUR:user=me\nRECUR:uid=1000\nRECUR:id=ubuntu\nRECUR:like=debian\nRECUR:version=24.04\nRECUR:name=Ubuntu 24.04.3 LTS\nRECUR:kvm=yes\nRECUR:end=yes\n";
    const FEDORA: &str = "RECUR:user=me\nRECUR:uid=1000\nRECUR:id=fedora\nRECUR:version=43\nRECUR:name=Fedora Linux 43\nRECUR:sudo=yes\nRECUR:end=yes\n";

    #[test]
    fn a_bare_server_gets_every_step() {
        let s = plan(&probe(DEBIAN));
        assert_eq!(
            s.commands,
            [
                "apt-get update",
                "DEBIAN_FRONTEND=noninteractive apt-get install -y incus",
                "usermod -aG incus-admin me",
                "incus profile device get default root pool >/dev/null 2>&1 || incus admin init --minimal",
            ]
        );
        assert!(!s.sudo && s.blocked.is_none());
        let notes = s.notes.join(" ");
        assert!(
            notes.contains("root-equivalent") && notes.contains("Recur never sees the password")
        );
        assert_eq!(
            s.found[0],
            ("System".into(), true, "Debian GNU/Linux 13 (trixie)".into())
        );
        assert_eq!(s.found[1].2, "not installed");
        assert_eq!(s.found[4].2, "no KVM, so sandboxes can only be containers");

        // Containers need no QEMU: VMs are a profile's choice.
        let u = plan(&probe(UBUNTU));
        assert!(!u.commands.iter().any(|c| c.contains("qemu")));
        assert!(u.found[4].1 && u.found[4].2.contains("qemu-system"));
        let f = plan(&probe(FEDORA));
        assert_eq!(f.commands[0], "dnf install -y incus");
        assert!(f.commands.iter().any(|c| c.contains("/etc/subuid")));
        assert!(f.sudo && !f.notes.join(" ").contains("Recur never sees the password"));
    }

    #[test]
    fn only_what_is_missing() {
        let has = |extra: &str| {
            plan(&probe(
                &DEBIAN.replace("RECUR:end", &format!("{extra}RECUR:end")),
            ))
        };
        let installed = has("RECUR:incus=6.0.4\n");
        assert_eq!(installed.commands.len(), 2);
        assert_eq!(installed.found[1].2, "6.0.4 installed");
        let member = has("RECUR:incus=6.0.4\nRECUR:admin=yes\nRECUR:listed=yes\n");
        assert_eq!(member.commands.len(), 1);
        assert!(member.commands[0].contains("admin init --minimal"));
        assert!(!member.notes.join(" ").contains("root-equivalent"));
        let ready = has(
            "RECUR:incus=6.0.4\nRECUR:admin=yes\nRECUR:initialized=yes\nRECUR:kvm=yes\nRECUR:qemu=yes\n",
        );
        assert!(ready.commands.is_empty() && ready.notes.is_empty());
        assert!(
            ready.found.iter().all(|(_, ok, _)| *ok),
            "{:?}",
            ready.found
        );
        // Seen on Ubuntu 24.04: Docker's FORWARD policy dropped what the build and gates sent out.
        let ready = "RECUR:incus=6.0.4\nRECUR:admin=yes\nRECUR:initialized=yes\nRECUR:docker=yes\n";
        let docker = has(ready);
        assert_eq!(docker.commands, section("docker", "me"));
        assert!(docker.commands[0].contains("iptables -I FORWARD $r -j ACCEPT"));
        assert!(docker.found.iter().any(|(w, ok, _)| w == "Docker" && !ok));
        assert!(
            has(&format!("{ready}RECUR:forward=yes\n"))
                .commands
                .is_empty()
        );
        // Added, and the connection is older than that.
        let stale = has("RECUR:incus=6.0.4\nRECUR:listed=yes\nRECUR:initialized=yes\n");
        assert!(stale.commands.is_empty());
        assert!(stale.notes[0].contains("ssh -O exit"));
        assert_eq!(
            stale.found[2].2,
            "me was added after this ssh connection opened"
        );
    }

    #[test]
    fn others_get_the_manual_steps() {
        for (id, version) in [
            ("debian", "12"),
            ("ubuntu", "22.04"),
            ("arch", ""),
            ("alpine", "3.20"),
        ] {
            let s = plan(&probe(&format!(
                "RECUR:user=me\nRECUR:uid=1000\nRECUR:id={id}\nRECUR:version={version}\nRECUR:end=yes\n"
            )));
            let b = s.blocked.unwrap();
            assert!(
                b.contains(MANUAL) && b.contains("incus admin init --minimal"),
                "{b}"
            );
            assert!(s.commands.is_empty());
        }
        let odd = plan(&probe(&DEBIAN.replace("user=me", "user=a b")));
        assert!(odd.blocked.is_some() && odd.commands.is_empty());
        // Half an answer is none.
        assert!(Probe::read(&shell::said("RECUR:user=me\n")).is_none());
    }

    #[test]
    fn what_is_shown_is_what_runs() {
        let s = plan(&probe(DEBIAN));
        for c in &s.commands {
            assert!(INSTALL.contains(&c.replace(" me", " USER")), "{c}");
        }
        assert_eq!(s.script(), format!("set -e\n{}\n", s.commands.join("\n")));
        let ssh = SshName::parse("me@box:2222").unwrap();
        let t = s.terminal(&ssh);
        assert!(t.starts_with("ssh -t -p 2222 me@box 'sudo sh -xc "), "{t}");
        // The terminal's shell hands ssh the remote command whole.
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(t.replacen("ssh -t -p 2222 me@box", "printf %s", 1))
            .output()
            .unwrap();
        let remote = String::from_utf8(out.stdout).unwrap();
        let line = format!("set -e; {}", s.commands.join("; "));
        assert_eq!(remote, format!("sudo sh -xc {}", shell::quote(&line)));
        assert!(!t.contains('\n'));
    }

    #[test]
    fn the_probe_script_reads_a_machine() {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(include_str!("probe.sh"))
            .output()
            .unwrap();
        let p = Probe::read(&shell::said(&String::from_utf8_lossy(&out.stdout))).unwrap();
        assert!(!p.user.is_empty() && p.uid != u32::MAX);
    }
}
