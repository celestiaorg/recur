//! Carrying out a plan, and pairing.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use super::probe::{Action, Plan, Probe, ServiceKind};
use super::{SshError, SshName};
use crate::artifact::Artifact;
use crate::{Runner, Secret, shell};

/// An upload over a slow line.
const LIMIT: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// What this device is called there.
    pub device: String,
    /// Update also while agents work; they resume when the host is up again.
    pub force: bool,
}

/// Does what `plan` says and pairs. A connection that breaks leaves the old state or the new one,
/// and doing it again works. `progress` gets one line per step.
pub async fn install(
    ssh: &SshName,
    plan: &Plan,
    artifact: &Artifact,
    options: &Options,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<(Runner, ServiceKind), SshError> {
    let service = apply(ssh, plan, artifact, options.force, progress).await?;
    progress("Pairing");
    let paired = pair(ssh, plan, &options.device).await?;
    Ok((paired.runner, service))
}

/// [`install`] without pairing.
pub async fn apply(
    ssh: &SshName,
    plan: &Plan,
    artifact: &Artifact,
    force: bool,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<ServiceKind, SshError> {
    if let Some(b) = &plan.blocked {
        return Err(SshError::Unsupported(b.clone()));
    }
    if artifact.version != plan.version {
        return Err(SshError::Failed(format!(
            "the plan is for version {}, not {}",
            plan.version, artifact.version
        )));
    }
    if plan.action == Action::Pair {
        return Ok(plan.service);
    }
    let said = put(ssh, plan, artifact, force, progress).await?;
    Ok(match said.get("service").map(String::as_str) {
        Some("detached") => ServiceKind::Detached,
        _ => plan.service,
    })
}

async fn put(
    ssh: &SshName,
    plan: &Plan,
    artifact: &Artifact,
    force: bool,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<BTreeMap<String, String>, SshError> {
    let run = async |url: &str, file: Option<&Path>| {
        let script = shell::vars(&[
            ("version", &artifact.version),
            ("sha512", &artifact.sha512),
            ("url", url),
            ("port", &plan.port.to_string()),
            (
                "service",
                match plan.service {
                    ServiceKind::Systemd => "systemd",
                    ServiceKind::Launchd => "launchd",
                    ServiceKind::Detached => "detached",
                },
            ),
            ("force", if force { "yes" } else { "" }),
            ("packages", plan.packages.as_deref().unwrap_or_default()),
        ])
        .ok_or_else(|| SshError::Failed("a value has a NUL".into()))?;
        let script = format!("{script}{}", include_str!("install.sh"));
        let ran = ssh.run(&script, file, LIMIT).await?;
        let said = shell::said(&ran.text());
        let why = said.get("why").cloned().unwrap_or_default();
        match said.get("failed").map(String::as_str) {
            None if ran.code == Some(0) && said.contains_key("status") => Ok(Ok(said)),
            None => Err(SshError::Failed(ran.said())),
            Some(f @ ("fetch" | "copy")) => Ok(Err((f.to_owned(), why))),
            Some("locked") => Err(SshError::Locked),
            Some("busy") => Err(SshError::Busy(why)),
            Some("rolledback") => Err(SshError::RolledBack(why)),
            Some("run") => Err(SshError::Failed(format!(
                "recur-host won't run there: {why}"
            ))),
            Some("packages") => Err(SshError::Failed(format!("installing packages: {why}"))),
            Some(_) => Err(SshError::Failed(why)),
        }
    };
    if let Some(url) = artifact.url.as_deref().filter(|_| plan.curl) {
        progress("Downloading recur-host there");
        if let Ok(said) = run(url, None).await? {
            return Ok(said);
        }
    }
    progress("Copying recur-host there");
    let file = artifact.file().await.map_err(SshError::Failed)?;
    run("", Some(&file))
        .await?
        .map_err(|(_, why)| SshError::Lost(why))
}

#[derive(Deserialize)]
struct Reply {
    token: String,
    machine: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    device: String,
}

/// A runner, and how it and this device call each other.
#[derive(Debug, Clone)]
pub struct Paired {
    pub runner: Runner,
    pub name: String,
    /// This device's id there.
    pub device: String,
}

/// A one-time code made there and exchanged over the same kind of connection. Nobody sees the
/// code, and it is in no argument.
pub async fn pair(ssh: &SshName, plan: &Plan, device: &str) -> Result<Paired, SshError> {
    // An install puts its own there.
    let cli = plan.cli.as_ref().filter(|_| plan.action == Action::Pair);
    let script = match cli {
        Some(c) => format!("cli={}\n", shell::quote(c)),
        None => "cli=\"$HOME/.local/share/recur-host/current/recur-cli\"\n".to_owned(),
    };
    let ran = ssh
        .run(
            &format!("{script}\"$cli\" host pair --json </dev/null"),
            None,
            Duration::from_secs(60),
        )
        .await?;
    let code: Option<serde_json::Value> = ran
        .text()
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l).ok());
    let code = code.ok_or_else(|| SshError::Failed(ran.said()))?;
    let field = |k: &str| code[k].as_str().unwrap_or_default().to_owned();
    let port = field("listen")
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .ok_or_else(|| SshError::Failed("the host isn't listening".into()))?;
    let body = serde_json::json!({
        "code": field("code"), "name": device, "kind": "desktop",
    })
    .to_string();
    let request = format!(
        "POST /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let answer = ssh.exchange(port, request.as_bytes()).await?;
    let answer = String::from_utf8_lossy(&answer);
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
    if !head.starts_with("HTTP/1.1 200") {
        let line = head.lines().next().unwrap_or("no response");
        return Err(SshError::Failed(format!("pairing: {line}")));
    }
    let paired: Reply =
        serde_json::from_str(body).map_err(|e| SshError::Failed(format!("pairing: {e}")))?;
    Ok(Paired {
        runner: Runner {
            address: ssh.address(port)?,
            token: Secret::new(paired.token),
            machine: paired.machine,
        },
        name: paired.name,
        device: paired.device,
    })
}

/// What [`uninstall`] would change. The data includes worktrees with work nobody committed.
pub fn uninstall_changes(p: &Probe, erase: bool) -> Vec<String> {
    let mut out = vec![
        "Stop recur-host and remove its service.".to_owned(),
        format!("Delete {}/.local/share/recur-host.", p.home),
    ];
    out.push(match erase {
        true => format!(
            "Delete {} and the worktrees in {}/.recur/worktrees, including unpushed work.",
            p.data_dir, p.home
        ),
        false => format!("Keep {} and the worktrees.", p.data_dir),
    });
    out
}

/// Takes the host off again; with `erase` its data and worktrees too.
pub async fn uninstall(ssh: &SshName, erase: bool, force: bool) -> Result<(), SshError> {
    let yes = |b| if b { "yes" } else { "" };
    let script = shell::vars(&[("erase", yes(erase)), ("force", yes(force))]).unwrap_or_default();
    let script = format!("{script}{}", include_str!("uninstall.sh"));
    let ran = ssh.run(&script, None, Duration::from_secs(120)).await?;
    let said = shell::said(&ran.text());
    let why = said.get("why").cloned().unwrap_or_default();
    match said.get("failed").map(String::as_str) {
        Some("busy") => Err(SshError::Busy(why)),
        Some(f) => Err(SshError::Failed(format!("{f} {why}"))),
        None if said.contains_key("end") => Ok(()),
        None => Err(SshError::Failed(ran.said())),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    /// What runs there owns the data, whoever installed it.
    #[test]
    fn data_of_a_recur_that_runs_is_not_erased() {
        let tmp = tempfile::Builder::new().prefix("un").tempdir_in("/tmp");
        let home = tmp.unwrap();
        let data = home.path().join("data");
        std::fs::create_dir_all(home.path().join("worktrees")).unwrap();
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("recur.db"), "work").unwrap();
        let run = || {
            let script = include_str!("uninstall.sh");
            let out = Command::new("/bin/sh")
                .args(["-c", &format!("erase=yes\nforce=\n{script}")])
                .env("HOME", home.path())
                .env("RECUR_DATA_DIR", &data)
                .env("RECUR_WORKTREES_DIR", home.path().join("worktrees"))
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let app = UnixListener::bind(data.join("open.sock")).unwrap();
        let said = run();
        assert!(said.contains("RECUR:failed=busy"), "{said}");
        assert!(data.join("recur.db").exists());
        // Its process is gone, and its socket is left.
        drop(app);
        let said = run();
        assert!(said.contains("RECUR:end=yes"), "{said}");
        assert!(!data.exists());
    }
}
