//! Setting Firecrab up on a Linux server over ssh, on this Linux machine, or on this Mac: what is
//! there, and the commands that would make it ready, which run only after a person agreed to them.
//! `install.sh` is every command there may be.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::incus::setup::Setup;
use crate::shell;
use crate::ssh::{SshError, SshName};

const INSTALL: &str = include_str!("install.sh");

/// Where the manual steps are.
pub const MANUAL: &str =
    "https://github.com/SteelCrab/firecrab/blob/v0.4.4/public-docs/getting-started/installation.md";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    pub user: String,
    pub uid: u32,
    /// `uname -s` and `-m`.
    pub os: String,
    pub arch: String,
    pub name: String,
    /// A Mac's chip.
    pub chip: String,
    pub kvm: bool,
    pub systemd: bool,
    /// `firecrab --version`, when it is installed.
    pub cli: Option<String>,
    /// The version its API says, when it answers.
    pub api: Option<String>,
    /// The dnsmasq service runs, and holds the DNS port that Firecrab's networks need.
    pub dnsmasq: bool,
    /// Recur's udev rule that gives each new Firecrab bridge its own address in its forwarding table.
    pub bridges: bool,
    /// `sudo` works without a password.
    pub sudo: bool,
}

/// Runs `script` there, or here without `at`: what it printed, and its exit code.
async fn run(
    at: Option<&SshName>,
    script: &str,
    limit: Duration,
) -> Result<(String, Option<i32>, String), SshError> {
    match at {
        Some(ssh) => {
            let ran = ssh.run(script, None, limit).await?;
            Ok((ran.text(), ran.code, ran.said()))
        }
        None => {
            let cmd = tokio::process::Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            let out = tokio::time::timeout(limit, cmd)
                .await
                .map_err(|_| {
                    SshError::Failed(format!("timed out after {} seconds", limit.as_secs()))
                })?
                .map_err(|e| SshError::Failed(e.to_string()))?;
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Ok((
                text,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ))
        }
    }
}

/// One round trip that changes nothing.
pub async fn probe(at: Option<&SshName>) -> Result<Probe, SshError> {
    let (text, _, said) = run(at, include_str!("probe.sh"), Duration::from_secs(60)).await?;
    Probe::read(&shell::said(&text)).ok_or_else(|| {
        let there = at.map_or("this computer".to_owned(), |s| s.to_string());
        SshError::Unsupported(format!("no usable POSIX shell on {there} ({said})"))
    })
}

impl Probe {
    fn read(m: &BTreeMap<String, String>) -> Option<Self> {
        m.get("end")?;
        let text = |k: &str| m.get(k).cloned().unwrap_or_default();
        let some = |k: &str| m.get(k).filter(|v| !v.is_empty()).cloned();
        let yes = |k: &str| m.get(k).is_some_and(|v| v == "yes");
        Some(Self {
            user: text("user"),
            uid: text("uid").parse().unwrap_or(u32::MAX),
            os: text("os"),
            arch: text("arch"),
            name: text("name"),
            chip: text("chip"),
            kvm: yes("kvm"),
            systemd: yes("systemd"),
            cli: some("cli"),
            api: some("api"),
            dnsmasq: yes("dnsmasq"),
            bridges: yes("bridges"),
            sudo: yes("sudo"),
        })
    }
}

/// The lines of a section of `install.sh`.
fn section(name: &str) -> Vec<String> {
    let mut lines = INSTALL.lines().skip_while(|l| *l != format!("## {name}"));
    lines.next();
    lines
        .take_while(|l| !l.starts_with("## "))
        .map(str::to_owned)
        .collect()
}

/// What setting Firecrab up there would do: `over_ssh` when `p` is of a server over ssh.
pub fn plan(p: &Probe, over_ssh: bool) -> Setup {
    let system = match p.name.trim() {
        "" => format!("an unknown {}", p.os),
        n => n.to_owned(),
    };
    let mut s = Setup {
        system: system.clone(),
        ..Setup::default()
    };
    let mut found = |what: &str, ok: bool, it: String| s.found.push((what.into(), ok, it));
    let mac = p.os == "Darwin";
    let api = match (&p.api, &p.cli) {
        (Some(v), _) => format!("{v} running on 127.0.0.1:5523"),
        (None, Some(v)) => format!("{v} installed, API not responding"),
        (None, None) => "not installed".into(),
    };
    if mac {
        // Apple documents nested virtualization for M3 and later; Firecrab checked it on an M5.
        let chip = p.chip.trim_start_matches("Apple ").to_owned();
        let generation = chip
            .strip_prefix('M')
            .and_then(|c| c.split(' ').next()?.parse::<u32>().ok());
        let major = p.name.trim_start_matches("macOS ").split('.').next();
        let macos = major.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        found("System", macos >= 15, system.clone());
        found("Chip", generation.is_some_and(|g| g >= 3), chip.clone());
        found("Firecrab", p.api.is_some(), api);
        if over_ssh {
            s.blocked = Some(format!(
                "Firecrab over ssh needs Linux, and this is {system}. On a Mac, Firecrab's VMs run inside its microManager, which only that Mac can reach. Add it as This Mac in Recur on that Mac."
            ));
        } else if macos < 15 || generation.is_none_or(|g| g < 3) {
            s.blocked = Some(format!(
                "Firecrab needs nested virtualization: Apple silicon M3 or later and macOS 15 or later. This Mac has {chip} with {system}. Use a Linux server with KVM instead."
            ));
        } else if p.api.is_none() {
            s.commands = section("macos");
            s.sudo = true;
            s.notes.push("`firecrab service install` downloads Debian and Firecracker, sets up a VM that runs Firecrab, and installs the latest Firecrab release regardless of the CLI version.".into());
        }
        return s;
    }
    let linux = p.os == "Linux";
    found("System", linux && p.systemd, system.clone());
    found(
        "KVM",
        p.kvm,
        match p.kvm {
            true => "/dev/kvm present".into(),
            false => "no /dev/kvm".into(),
        },
    );
    found("Firecrab", p.api.is_some(), api);
    if p.dnsmasq {
        found("Port 53", false, "in use by the dnsmasq service".into());
    }
    if linux && !p.bridges {
        found("Bridges", false, "can't reach their own host".into());
    }
    if !linux || !p.systemd {
        s.blocked = Some(format!(
            "Firecrab needs Linux with systemd, and this is {system}. Install it following {MANUAL}, then Check again."
        ));
        return s;
    }
    if !p.kvm {
        s.blocked = Some(format!(
            "{system} has no /dev/kvm, so Firecracker can't start VMs. Turn on virtualization in the firmware (or nested virtualization if this machine is a VM), then Check again."
        ));
        return s;
    }
    if p.api.is_none() {
        s.commands.extend(section("linux"));
    }
    if p.dnsmasq {
        s.commands.extend(section("dnsmasq"));
    }
    // Firecrab sets a new bridge's address to the one it has, which leaves it out of the bridge's
    // forwarding table unless udev changed it first: then no VM reaches the bridge's DNS.
    if !p.bridges {
        s.commands.extend(section("bridges"));
    }
    s.sudo = p.sudo || p.uid == 0;
    if !s.commands.is_empty() && !s.sudo {
        s.notes.push("sudo needs a password there, so Install opens a terminal to run these commands where you type it. Recur never sees the password.".into());
    }
    s
}

/// The one line a terminal of this machine runs, where sudo asks for the password.
pub fn terminal(at: Option<&SshName>, setup: &Setup) -> String {
    let script = format!("set -e; {}", setup.commands.join("; "));
    let line = format!("sh -xc {}", shell::quote(&script));
    match at {
        Some(ssh) => format!("ssh -t {} {}", ssh.command(), shell::quote(&line)),
        None => line,
    }
}

/// Runs the plan's commands there as the user. Changes nothing when `setup` is not what [`plan`]
/// says now.
pub async fn apply(at: Option<&SshName>, setup: &Setup) -> Result<Setup, SshError> {
    let now = plan(&probe(at).await?, at.is_some());
    if now.commands != setup.commands {
        return Err(SshError::Failed(
            "The machine changed since you checked. Review the plan again.".into(),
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
    let script = format!("{{ {}}} 2>&1", now.script());
    let (text, code, _) = run(at, &script, Duration::from_secs(3600)).await?;
    if code != Some(0) {
        let last: Vec<&str> = text.lines().rev().take(8).collect();
        let last: Vec<&str> = last.into_iter().rev().collect();
        return Err(SshError::Failed(format!(
            "Firecrab setup failed: {}",
            last.join("\n")
        )));
    }
    Ok(plan(&probe(at).await?, at.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(text: &str) -> Probe {
        Probe::read(&shell::said(text)).unwrap()
    }

    const UBUNTU: &str = "RECUR:user=me\nRECUR:uid=1000\nRECUR:os=Linux\nRECUR:arch=x86_64\nRECUR:name=Ubuntu 24.04.5 LTS\nRECUR:kvm=yes\nRECUR:systemd=yes\nRECUR:end=yes\n";
    const MAC: &str = "RECUR:user=me\nRECUR:uid=501\nRECUR:os=Darwin\nRECUR:arch=arm64\nRECUR:name=macOS 26.3.1\nRECUR:chip=Apple M4 Max\nRECUR:end=yes\n";

    fn with(base: &str, extra: &str) -> Probe {
        probe(&base.replace("RECUR:end", &format!("{extra}RECUR:end")))
    }

    #[test]
    fn a_bare_server_gets_the_pinned_installer() {
        let s = plan(&probe(UBUNTU), true);
        assert_eq!(s.commands, [section("linux"), section("bridges")].concat());
        assert!(s.commands[0].contains("/download/v0.4.4/install.sh"));
        assert!(s.commands[1].contains("sha256sum -c -"));
        assert_eq!(
            s.commands[2],
            "bash /tmp/firecrab-install.sh --version v0.4.4"
        );
        assert!(!s.sudo && s.blocked.is_none());
        assert!(s.notes[0].contains("Recur never sees the password"));
        assert_eq!(
            s.found[2],
            ("Firecrab".into(), false, "not installed".into())
        );

        let ready = with(
            UBUNTU,
            "RECUR:api=0.4.4\nRECUR:bridges=yes\nRECUR:sudo=yes\n",
        );
        let r = plan(&ready, true);
        assert!(r.commands.is_empty() && r.notes.is_empty() && r.blocked.is_none());
        assert!(r.found.iter().all(|(_, ok, _)| *ok), "{:?}", r.found);
        assert_eq!(r.found[2].2, "0.4.4 running on 127.0.0.1:5523");
    }

    #[test]
    fn the_dns_port_that_the_installers_dnsmasq_takes() {
        // Seen on Ubuntu 24.04: the dnsmasq package's own service held port 53 on every address.
        let s = plan(
            &with(
                UBUNTU,
                "RECUR:api=0.4.4\nRECUR:dnsmasq=yes\nRECUR:bridges=yes\nRECUR:sudo=yes\n",
            ),
            true,
        );
        assert_eq!(
            s.commands,
            [
                "sudo systemctl disable --now dnsmasq",
                "sudo systemctl restart firecrab-helper"
            ]
        );
        assert!(s.sudo && s.found.iter().any(|(w, ok, _)| w == "Port 53" && !ok));
    }

    #[test]
    fn new_bridges_get_their_own_address() {
        // Seen on Ubuntu 24.04 with Firecrab 0.4.4: most new networks dropped every unicast frame
        // to their gateway, so a VM's DNS readiness check failed.
        let s = plan(&with(UBUNTU, "RECUR:api=0.4.4\nRECUR:sudo=yes\n"), true);
        assert_eq!(s.commands, section("bridges"));
        assert!(s.commands[0].contains("bridge fdb replace $attr{address} dev %k self local"));
        assert!(s.found.iter().any(|(w, ok, _)| w == "Bridges" && !ok));
    }

    #[test]
    fn what_cannot_run_it_says_why() {
        let no_kvm = plan(&probe(&UBUNTU.replace("RECUR:kvm=yes\n", "")), true);
        assert!(no_kvm.blocked.unwrap().contains("no /dev/kvm"));
        assert!(no_kvm.commands.is_empty());
        let alpine = plan(&probe(&UBUNTU.replace("RECUR:systemd=yes\n", "")), true);
        assert!(alpine.blocked.unwrap().contains(MANUAL));
        let old = plan(&probe(&MAC.replace("M4 Max", "M2 Pro")), false);
        assert!(old.blocked.unwrap().contains("M3 or later"));
        let far = plan(&probe(MAC), true);
        assert!(far.blocked.unwrap().contains("as This Mac"));
        assert!(Probe::read(&shell::said("RECUR:user=me\n")).is_none());
    }

    #[test]
    fn a_mac_gets_the_cli_and_its_service() {
        let s = plan(&probe(MAC), false);
        assert_eq!(s.commands, section("macos"));
        assert!(s.commands[1].contains("shasum -a 256 -c -"));
        assert!(s.commands[3].ends_with("service install --yes"));
        // Nothing asks a password: Install runs them.
        assert!(s.sudo && s.blocked.is_none());
        assert!(s.notes[0].contains("latest Firecrab release"));
        assert_eq!(s.found[1], ("Chip".into(), true, "M4 Max".into()));
        let ready = plan(&with(MAC, "RECUR:api=0.4.4\n"), false);
        assert!(ready.commands.is_empty());
    }

    #[test]
    fn what_is_shown_is_what_runs() {
        let s = plan(&probe(UBUNTU), true);
        for c in &s.commands {
            assert!(INSTALL.lines().any(|l| l == c), "{c}");
        }
        let ssh = SshName::parse("me@box:2222").unwrap();
        let t = terminal(Some(&ssh), &s);
        assert!(t.starts_with("ssh -t -p 2222 me@box 'sh -xc "), "{t}");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(t.replacen("ssh -t -p 2222 me@box", "printf %s", 1))
            .output()
            .unwrap();
        let line = format!("set -e; {}", s.commands.join("; "));
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("sh -xc {}", shell::quote(&line))
        );
        assert_eq!(
            terminal(None, &s),
            format!("sh -xc {}", shell::quote(&line))
        );
    }

    #[test]
    fn the_checksums_are_the_releases() {
        // From SHA256SUMS of v0.4.4, whose lines name `./install.sh`.
        assert!(INSTALL.contains("7e060590a5f4e2a8b5292679efc6cbcca521e1f0de6d8d6d31bca83fd1426d3b  /tmp/firecrab-install.sh"));
        assert!(INSTALL.contains("e016e1359ae7ebe89d424fcf787d9fed56cf6026322786757f536814ed3bdce3  /tmp/firecrab-install-cli.sh"));
        assert_eq!(INSTALL.matches("v0.4.4").count(), 4);
    }

    #[tokio::test]
    async fn the_probe_script_reads_this_machine() {
        let p = super::probe(None).await.unwrap();
        assert!(!p.user.is_empty() && p.uid != u32::MAX && !p.os.is_empty());
    }
}
