//! `recur-host` on a machine reached by the system `ssh`, with the user's own config and agent.

mod install;
mod probe;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::oneshot;

pub use install::{Options, Paired, apply, install, pair, uninstall, uninstall_changes};
pub use probe::{Action, Host, Need, Plan, Probe, ServiceKind, plan, plan_for, probe};

use crate::shell;

const MAX_OUT: u64 = 1 << 20;
const MAX_ERR: u64 = 64 << 10;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("{0}")]
    Name(String),
    /// `ssh` could not connect or sign in, in its own words. Nothing ran.
    #[error("{0}")]
    Connection(String),
    /// The connection ended or went silent while something ran: either the old or the new state
    /// is there, and trying again is safe.
    #[error("the connection was lost: {0}")]
    Lost(String),
    /// This machine cannot be a runner.
    #[error("{0}")]
    Unsupported(String),
    /// Agents are working there.
    #[error("{0}")]
    Busy(String),
    /// Another install runs there.
    #[error("another install is running on that machine")]
    Locked,
    /// The new version did not answer; what was there before runs again.
    #[error("the new version did not start, and the old one was put back: {0}")]
    RolledBack(String),
    #[error("{0}")]
    Failed(String),
}

impl SshError {
    /// What a person does about it, where ssh runs `on` a machine.
    pub fn next_step(&self, name: &SshName, on: &str) -> Option<String> {
        let Self::Connection(said) = self else {
            return match self {
                Self::Lost(_) => Some("Nothing was left half-finished there. Try again.".into()),
                _ => None,
            };
        };
        let has = |s: &str| said.to_ascii_lowercase().contains(s);
        Some(if has("host identification has changed") {
            format!(
                "Its host key doesn't match the one {on} has saved. If the change is expected, remove the old key on {on} with: ssh-keygen -R {name}"
            )
        } else if has("host key verification failed") || has("no matching host key") {
            format!(
                "Run this once in a terminal on {on} and accept its key: ssh {}",
                name.command()
            )
        } else if has("permission denied") || has("too many authentication failures") {
            format!(
                "Recur can't answer ssh prompts, so it needs key auth: the key on {on} must be loaded in its ssh agent (ssh-add) or have no passphrase, and be in ~/.ssh/authorized_keys on the machine. This must work without a prompt: ssh {}",
                name.command()
            )
        } else if has("could not resolve") || has("name or service not known") {
            format!(
                "{on} can't resolve that host name. Check the spelling, or add it to the ssh config on {on}."
            )
        } else if has("connection refused") {
            "The machine is reachable, but no ssh server is running. Turn on Remote Login (macOS) or start sshd."
                .to_owned()
        } else if has("timed out")
            || has("no route to host")
            || has("unreachable")
            || has("not answer")
        {
            format!("Check that it's on and reachable from {on}.")
        } else {
            format!(
                "This must work on {on} without a prompt: ssh {}",
                name.command()
            )
        })
    }
}

/// `[user@]host[:port]` as given to `ssh`, or an alias of the user's ssh config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshName {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

/// What ssh itself refuses in names since 9.6, since a config's `ProxyCommand` or `Match exec` may
/// hand them to a shell.
fn bad(s: &str, also: &str) -> bool {
    s.is_empty()
        || s.starts_with('-')
        || s.chars()
            .any(|c| c.is_control() || "'`\"$;&<>|(){}".contains(c) || also.contains(c))
}

impl SshName {
    pub fn parse(s: &str) -> Result<Self, SshError> {
        let err = || {
            SshError::Name(format!(
                "{s:?} isn't a valid ssh address: use [user@]host[:port]"
            ))
        };
        let rest = s.trim().strip_prefix("ssh://").unwrap_or(s.trim());
        let (user, rest) = match rest.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_owned()), h),
            None => (None, rest),
        };
        let (host, port) = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((h, "")) => (h, None),
            Some((h, p)) => (h, Some(p.strip_prefix(':').ok_or_else(err)?)),
            // A bare IPv6 address has no port.
            None if rest.matches(':').count() > 1 => (rest, None),
            None => match rest.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (rest, None),
            },
        };
        let port = port.map(|p| p.parse().map_err(|_| err())).transpose()?;
        let user_ok = user
            .as_deref()
            .is_none_or(|u| !bad(u, "") && !u.ends_with('\\'));
        if bad(host, "\\/ []") || !user_ok || port == Some(0) {
            return Err(err());
        }
        Ok(Self {
            user,
            host: host.to_owned(),
            port,
        })
    }

    /// The address a client dials, for a host listening on `port` there.
    pub fn address(&self, port: u16) -> Result<String, SshError> {
        let url = self.url()?;
        Ok(match port {
            DEFAULT_PORT => url,
            p => format!("{url}?port={p}"),
        })
    }

    /// `ssh://[user@]host[:port]`, as Docker's `--host` takes it.
    pub fn url(&self) -> Result<String, SshError> {
        let bad = |()| {
            SshError::Name(format!(
                "{self} can't be used in an address: give it an alias in your ssh config"
            ))
        };
        let host = match self.host.contains(':') {
            true => format!("[{}]", self.host),
            false => self.host.clone(),
        };
        let mut url = url::Url::parse(&format!("ssh://{host}"))
            .map_err(|e| SshError::Name(format!("{self}: {e}")))?;
        url.set_username(self.user.as_deref().unwrap_or_default())
            .map_err(bad)?;
        url.set_port(self.port).map_err(bad)?;
        // A client gives ssh the name as it is in the address.
        if url.username() != self.user.as_deref().unwrap_or_default() {
            return Err(bad(()));
        }
        Ok(url.to_string())
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// The name and port of what [`SshName::address`] made.
    pub fn of_address(address: &str) -> Result<(Self, u16), SshError> {
        let url = url::Url::parse(address).map_err(|e| SshError::Name(e.to_string()))?;
        let port = url
            .query_pairs()
            .find_map(|(k, v)| (k == "port").then(|| v.parse().ok())?);
        let name = address.split('?').next().unwrap_or_default();
        let name = name.trim_end_matches('/');
        Ok((Self::parse(name)?, port.unwrap_or(DEFAULT_PORT)))
    }

    /// As `ssh` takes it on a command line.
    pub(crate) fn command(&self) -> String {
        let host = match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        };
        match self.port {
            Some(p) => format!("-p {p} {host}"),
            None => host,
        }
    }

    /// What `ssh` takes to run `remote` there, with no forwards.
    pub(crate) fn to_run(&self, remote: String) -> Vec<String> {
        let mut args = self.args();
        args.extend(["-o", "ClearAllForwardings=yes", "--"].map(str::to_owned));
        args.extend([self.host.clone(), remote]);
        args
    }

    fn args(&self) -> Vec<String> {
        // The user's config may forward ports, keep a command for this host, or ask for a tty.
        let mut args: Vec<String> = [
            "BatchMode=yes",
            "ConnectTimeout=15",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
            "RemoteCommand=none",
            "RequestTTY=no",
            "ForwardAgent=no",
            "ForwardX11=no",
        ]
        .iter()
        .flat_map(|o| ["-o".to_owned(), (*o).to_owned()])
        .collect();
        if let Some(p) = self.port {
            args.extend(["-p".to_owned(), p.to_string()]);
        }
        if let Some(u) = &self.user {
            args.extend(["-l".to_owned(), u.clone()]);
        }
        args
    }

    /// Runs `script` with `/bin/sh` there; `payload`, a local file, is its standard input.
    pub(crate) async fn run(
        &self,
        script: &str,
        payload: Option<&Path>,
        limit: Duration,
    ) -> Result<Ran, SshError> {
        let script = shell::whole(script);
        let args = self.to_run(shell::run_stdin(script.len()));
        let payload = match payload {
            Some(p) => Some(
                tokio::fs::File::open(p)
                    .await
                    .map_err(|e| SshError::Failed(format!("{}: {e}", p.display())))?,
            ),
            None => None,
        };
        let feed = async |mut to: tokio::process::ChildStdin, _| {
            // A write that fails is the other side's ending, which says why by itself.
            if to.write_all(script.as_bytes()).await.is_ok()
                && let Some(mut f) = payload
            {
                let _ = tokio::io::copy(&mut f, &mut to).await;
            }
        };
        ssh(&args, feed, limit).await
    }

    /// What `ssh` takes to run `command`, already shell text, there.
    pub(crate) fn argv(&self, command: &str) -> Vec<String> {
        let mut args = self.args();
        args.extend(["-o", "ClearAllForwardings=yes", "--"].map(str::to_owned));
        args.extend([self.host.clone(), command.to_owned()]);
        args
    }

    /// Sends `request` to the loopback port there and reads the answer to its end.
    pub(crate) async fn exchange(&self, port: u16, request: &[u8]) -> Result<Vec<u8>, SshError> {
        let mut args = self.args();
        args.extend(["-W".to_owned(), format!("127.0.0.1:{port}")]);
        args.extend(["--".to_owned(), self.host.clone()]);
        // Open until the answer ended: closing it closes the forward.
        let feed = async |mut to: tokio::process::ChildStdin, answered: oneshot::Receiver<()>| {
            let _ = to.write_all(request).await;
            let _ = answered.await;
        };
        let ran = ssh(&args, feed, Duration::from_secs(60)).await?;
        match ran.out.is_empty() {
            true => Err(SshError::Failed(ran.said())),
            false => Ok(ran.out),
        }
    }
}

impl std::fmt::Display for SshName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(u) = &self.user {
            write!(f, "{u}@")?;
        }
        f.write_str(&self.host)?;
        match self.port {
            Some(p) => write!(f, ":{p}"),
            None => Ok(()),
        }
    }
}

/// `recur_remote::DEFAULT_PORT`, which is above this crate.
pub(crate) const DEFAULT_PORT: u16 = 7391;

pub(crate) struct Ran {
    pub out: Vec<u8>,
    err: String,
    pub code: Option<i32>,
}

impl Ran {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// The last of what it complained about.
    pub fn said(&self) -> String {
        let lines: Vec<&str> = self.err.lines().filter(|l| !l.trim().is_empty()).collect();
        let last = &lines[lines.len().saturating_sub(5)..];
        match last.is_empty() {
            true => "no error output".to_owned(),
            false => last.join("\n"),
        }
    }
}

async fn ssh(
    args: &[String],
    feed: impl AsyncFnOnce(tokio::process::ChildStdin, oneshot::Receiver<()>),
    limit: Duration,
) -> Result<Ran, SshError> {
    let mut child = tokio::process::Command::new("ssh")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                SshError::Failed("ssh isn't on this machine's PATH".into())
            }
            _ => SshError::Failed(format!("ssh: {e}")),
        })?;
    let (Some(stdin), Some(out), Some(err)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(SshError::Failed("couldn't open pipes to ssh".into()));
    };
    let (ended, answered) = oneshot::channel();
    let (mut said, mut complained) = (Vec::new(), Vec::new());
    let reading = async {
        let mut out = out.take(MAX_OUT);
        let mut err = err.take(MAX_ERR);
        let _ = tokio::join!(
            async {
                let _ = out.read_to_end(&mut said).await;
                drop(ended);
            },
            err.read_to_end(&mut complained)
        );
        child.wait().await
    };
    let status = {
        let feeding = feed(stdin, answered);
        tokio::pin!(feeding, reading);
        let both = async {
            tokio::select! {
                status = &mut reading => status,
                () = &mut feeding => reading.await,
            }
        };
        match tokio::time::timeout(limit, both).await {
            Ok(s) => s.map_err(|e| SshError::Failed(format!("ssh: {e}")))?,
            Err(_) => {
                return Err(SshError::Lost(format!(
                    "timed out after {} seconds",
                    limit.as_secs()
                )));
            }
        }
    };
    let ran = Ran {
        out: said,
        err: String::from_utf8_lossy(&complained).into_owned(),
        code: status.code(),
    };
    // 255 is ssh's own; scripts here never end with it.
    match ran.code {
        Some(255) if ran.out.is_empty() => Err(SshError::Connection(ran.said())),
        Some(255) | None => Err(SshError::Lost(ran.said())),
        _ => Ok(ran),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let n = |s| SshName::parse(s).unwrap();
        assert_eq!(n("josh@mini:2222").to_string(), "josh@mini:2222");
        assert_eq!(n("a.b@corp.com@host").user.as_deref(), Some("a.b@corp.com"));
        assert_eq!(n("CORP\\me@host").user.as_deref(), Some("CORP\\me"));
        assert_eq!(n("ssh://me@[::1]:22").host, "::1");
        assert_eq!(n("fd7a::5").port, None);
        for bad in [
            "",
            "-oProxyCommand=x",
            "-l@host",
            "x@-h",
            "h:0",
            "h:x",
            "h:99999",
            "a b",
            "h;id",
            "$(id)@h",
            "`id`",
            "h'",
            "u'@h",
            "u\\@h",
            "h\nx",
            "a/b",
            "[::1",
            "@h",
        ] {
            assert!(SshName::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn addresses_are_ones_a_client_reads_back() {
        for (name, port, want) in [
            ("mini", 7391, "ssh://mini"),
            ("josh@mini:2222", 7400, "ssh://josh@mini:2222?port=7400"),
            ("me@::1", 7391, "ssh://me@[::1]"),
        ] {
            let got = SshName::parse(name).unwrap().address(port).unwrap();
            assert_eq!(got, want);
            let target = recur_remote::Target::parse(&got).unwrap();
            assert!(matches!(target, recur_remote::Target::Ssh { port: p, .. } if p == port));
            let back = SshName::of_address(&got).unwrap();
            assert_eq!(back, (SshName::parse(name).unwrap(), port));
        }
    }

    #[test]
    fn ssh_errors_say_what_to_do() {
        let name = SshName::parse("me@mini:2222").unwrap();
        let next = |said: &str| {
            SshError::Connection(said.into())
                .next_step(&name, "laptop")
                .unwrap()
        };
        for (said, want) in [
            (
                "No ED25519 host key is known for mini and you have requested strict checking.\nHost key verification failed.",
                "ssh -p 2222 me@mini",
            ),
            (
                "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed.",
                "ssh-keygen -R",
            ),
            ("me@mini: Permission denied (publickey).", "ssh-add"),
            (
                "ssh: Could not resolve hostname mini: nodename nor servname provided",
                "spelling",
            ),
            (
                "ssh: connect to host mini port 22: Connection refused",
                "Remote Login",
            ),
            (
                "ssh: connect to host mini port 22: Operation timed out",
                "reachable from laptop",
            ),
            (
                "kex_exchange_identification: read",
                "on laptop without a prompt",
            ),
        ] {
            assert!(next(said).contains(want), "{said}: {}", next(said));
        }
        let said = SshError::Unsupported("too old".into()).next_step(&name, "x");
        assert_eq!(said, None);
    }

    #[test]
    fn arguments_end_before_the_name() {
        let n = SshName::parse("josh@mini:2222").unwrap();
        let args = n.args().join(" ");
        assert!(args.contains("BatchMode=yes") && args.ends_with("-p 2222 -l josh"));
    }
}
