//! `recur host`: run the headless host, manage its devices over the local socket, and install it
//! as a service. The backend lives in the `recur-host` binary beside this one.

use std::fmt::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand, ValueEnum};
use recur_platform::openipc::{self, HostRequest, IpcError, Request};
use recur_platform::pairing;
use serde_json::Value;

use crate::{CliError, Io, paths};

const LABEL: &str = "build.recur.host";
const UNIT: &str = "recur-host.service";
const STOP_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Args)]
pub struct Host {
    #[command(flatten)]
    listen: Listen,
    #[command(subcommand)]
    command: Option<HostCommand>,
}

#[derive(Args, Default)]
struct Listen {
    /// IP:PORT to listen on (default 127.0.0.1:7391); a tailnet address is also accepted
    #[arg(long, value_name = "IP:PORT")]
    listen: Option<String>,
    /// listen on an address where traffic is not encrypted
    #[arg(long)]
    allow_unencrypted: bool,
}

impl Listen {
    fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(l) = &self.listen {
            args.extend(["--listen".to_owned(), l.clone()]);
        }
        if self.allow_unencrypted {
            args.push("--allow-unencrypted".to_owned());
        }
        args
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Desktop,
    Phone,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
        }
    }
}

#[derive(Subcommand)]
enum HostCommand {
    /// Print a one-time code that pairs a device
    Pair {
        /// what the code may pair; a desktop can do anything you can do over ssh
        #[arg(long, value_enum, default_value = "desktop")]
        kind: Kind,
        /// the address the device reaches this host at, e.g. https://mini.tailnet.ts.net
        /// after `tailscale serve`; without it, a phone opens Recur's website, which reaches
        /// this host through a relay
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        #[arg(long, conflicts_with = "url")]
        json: bool,
    },
    /// Show whether the host is running and where it listens
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop the host and wait until it has ended
    Stop {
        /// only when no agent is working
        #[arg(long)]
        if_idle: bool,
    },
    /// List paired devices
    Devices,
    /// Unpair a device and close its connections
    Revoke {
        /// the id `recur host devices` shows
        device: String,
    },
    /// Have an always-on Recur manage this machine, which connects to it by itself
    Join {
        /// the pairing link `recur host pair` prints there; or its address (ssh://, ws:// on
        /// loopback or a tailnet, wss://) followed by the code
        address: String,
        /// the code, with an address
        code: Option<String>,
    },
    /// Leave it again
    Leave,
    /// Install recur-host on a machine over this one's ssh, and add it; or update the one there
    Add {
        /// [user@]host[:port], or a name of your ssh config
        ssh: String,
        /// do it without asking
        #[arg(long)]
        yes: bool,
        /// update also while agents work there
        #[arg(long)]
        force: bool,
    },
    /// Run the host as a service that starts by itself (systemd on Linux, launchd on macOS)
    Install {
        #[command(flatten)]
        listen: Listen,
        /// Linux: a system service, for the user who runs this with sudo
        #[arg(long)]
        system: bool,
        /// print the service file instead of installing it
        #[arg(long)]
        print: bool,
    },
    /// Stop and remove the service
    Uninstall {
        /// Linux: the system service
        #[arg(long)]
        system: bool,
    },
}

pub fn run(host: Host, io: &mut Io) -> Result<(), CliError> {
    match host.command {
        None => Err(CliError::Msg(exec(&host.listen))),
        Some(HostCommand::Pair {
            kind, json: true, ..
        }) => {
            let kind = kind.name().to_owned();
            json(HostRequest::Pair { kind }, io)
        }
        Some(HostCommand::Pair { kind, url, .. }) => pair(kind, url, io),
        Some(HostCommand::Status { json: true }) => json(HostRequest::Status, io),
        Some(HostCommand::Status { .. }) => status(io),
        Some(HostCommand::Stop { if_idle }) => stop(if_idle).map_err(CliError::Msg),
        Some(HostCommand::Devices) => devices(io),
        Some(HostCommand::Revoke { device }) => {
            ask(HostRequest::Revoke { device }).map_err(CliError::Msg)?;
            Ok(())
        }
        Some(HostCommand::Join { address, code }) => {
            let req = HostRequest::Join {
                target: address,
                code: code.unwrap_or_default(),
            };
            let joined = ask(req).map_err(CliError::Msg)?;
            let _ = writeln!(
                io.out,
                "{} manages this machine now: it can do here what you can.",
                text(&joined, "name")
            );
            Ok(())
        }
        Some(HostCommand::Leave) => {
            ask(HostRequest::Leave).map_err(CliError::Msg)?;
            Ok(())
        }
        Some(HostCommand::Add { ssh, yes, force }) => {
            add(&ssh, yes, force, io).map_err(CliError::Msg)
        }
        Some(HostCommand::Install {
            listen,
            system,
            print,
        }) => {
            let service = Service::new(&listen, system).map_err(CliError::Msg)?;
            if print {
                let _ = write!(io.out, "{}", service.text);
                return Ok(());
            }
            service.install(io).map_err(CliError::Msg)
        }
        Some(HostCommand::Uninstall { system }) => uninstall(system).map_err(CliError::Msg),
    }
}

/// Shows what would change on the other machine, asks, and does it.
fn add(ssh: &str, yes: bool, force: bool, io: &mut Io) -> Result<(), String> {
    let ssh = ssh.to_owned();
    let plan = ask(HostRequest::PlanHost { ssh: ssh.clone() })?;
    let lines = |key: &str| -> Vec<String> {
        let all = plan[key].as_array().into_iter().flatten();
        all.filter_map(|v| v.as_str().map(str::to_owned)).collect()
    };
    let changes = lines("changes");
    let _ = writeln!(io.out, "On {ssh} ({}):", text(&plan, "system"));
    for c in &changes {
        let _ = writeln!(io.out, "  - {c}");
    }
    for n in lines("notes") {
        let _ = writeln!(io.out, "Note: {n}");
    }
    if !text(&plan, "blocked").is_empty() {
        return Err(text(&plan, "blocked").to_owned());
    }
    if !yes && !confirm(io)? {
        return Err("nothing was changed".into());
    }
    ask(HostRequest::AddHost {
        ssh: ssh.clone(),
        changes,
        force,
    })?;
    let mut said = String::new();
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let job = ask(HostRequest::HostJob { ssh: ssh.clone() })?;
        let (step, error) = (text(&job, "step"), text(&job, "error"));
        if step != said {
            let hint = match job["busy"] == true {
                true => " (--force does not wait)",
                false => "",
            };
            let _ = writeln!(io.out, "{step}{hint}");
            step.clone_into(&mut said);
        }
        let over = job["done"] == true || !error.is_empty() || text(&job, "id").is_empty();
        if over {
            let _ = ask(HostRequest::CancelHost { ssh });
            if !error.is_empty() {
                return Err(error.to_owned());
            }
            let _ = writeln!(io.out, "Done: it is one of this machine's machines.");
            return Ok(());
        }
    }
}

fn confirm(io: &mut Io) -> Result<bool, String> {
    use std::io::{BufRead as _, IsTerminal as _};
    if !std::io::stdin().is_terminal() {
        return Err("nobody to ask: pass --yes to do this".into());
    }
    let _ = write!(io.out, "Do this? [y/N] ");
    let _ = io.out.flush();
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);
    read.map_err(|e| e.to_string())?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// Becomes `recur-host`; returns only when that fails.
fn exec(listen: &Listen) -> String {
    match host_binary() {
        Ok(bin) => {
            let e = Command::new(&bin).args(listen.args()).exec();
            format!("{}: {e}", bin.display())
        }
        Err(e) => e,
    }
}

/// `$RECUR_HOST_BIN`, or `recur-host` beside this binary (resolved: `recur` is a symlink).
fn host_binary() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("RECUR_HOST_BIN").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    let bin = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| e.to_string())?
        .with_file_name("recur-host");
    if bin.is_file() {
        return Ok(bin);
    }
    Err(format!("{} is missing; reinstall Recur", bin.display()))
}

fn ask(req: HostRequest) -> Result<Value, String> {
    let sock = paths::open_sock_path()?;
    let req = Request {
        host: Some(req),
        ..Request::default()
    };
    match openipc::call(Path::new(&sock), &req) {
        Ok(res) if res.ok => res
            .host
            .ok_or_else(|| "the running Recur does not support `recur host`; update it".to_owned()),
        Ok(res) => Err(res.error),
        Err(IpcError::Dial(_)) => Err(
            "no host is running here; start one with `recur host` or `recur host install`"
                .to_owned(),
        ),
        Err(e) => Err(e.to_string()),
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn json(req: HostRequest, io: &mut Io) -> Result<(), CliError> {
    let reply = ask(req).map_err(CliError::Msg)?;
    let _ = writeln!(io.out, "{reply}");
    Ok(())
}

fn stop(if_idle: bool) -> Result<(), String> {
    let data = PathBuf::from(paths::data_dir()?);
    ask(HostRequest::Stop { if_idle })?;
    let until = Instant::now() + STOP_TIMEOUT;
    while openipc::try_lock_data_dir(&data).is_err() {
        if Instant::now() > until {
            return Err("the host is still stopping".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn status(io: &mut Io) -> Result<(), CliError> {
    let s = ask(HostRequest::Status).map_err(CliError::Msg)?;
    let listen = s["listen"]
        .as_str()
        .unwrap_or("off (`recur config set remoteControl true`)");
    let _ = writeln!(
        io.out,
        "name         {}\nmachine      {}\nversion      {}\nlistening    {listen}\ndevices      {}\nconnections  {}",
        text(&s, "name"),
        text(&s, "machine"),
        text(&s, "app"),
        s["devices"],
        s["connections"],
    );
    let m = &s["manager"];
    if m.is_object() {
        let _ = writeln!(
            io.out,
            "manager      {} ({})",
            text(m, "name"),
            text(m, "state")
        );
    }
    Ok(())
}

fn devices(io: &mut Io) -> Result<(), CliError> {
    let list = ask(HostRequest::Devices).map_err(CliError::Msg)?;
    let list = list.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        let _ = writeln!(io.out, "no paired devices");
    }
    for d in &list {
        let _ = writeln!(
            io.out,
            "{}  {:<8} {:<24} last seen {}",
            text(d, "id"),
            text(d, "kind"),
            text(d, "name"),
            ago(d["lastSeen"].as_i64().unwrap_or_default()),
        );
    }
    Ok(())
}

fn ago(ms: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    match (now - ms).max(0) / 1000 {
        s if s < 60 => "just now".to_owned(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

fn pair(kind: Kind, url: Option<String>, io: &mut Io) -> Result<(), CliError> {
    if let Some(u) = &url {
        pairing::check_url(u).map_err(|e| CliError::Msg(format!("--url {e}")))?;
    }
    let name = kind.name().to_owned();
    let p = ask(HostRequest::Pair { kind: name }).map_err(CliError::Msg)?;
    let (code, listen) = (text(&p, "code"), text(&p, "listen"));
    let _ = writeln!(
        io.out,
        "Pairing code for {}: {code}\nIt works once, for 10 minutes.",
        text(&p, "name")
    );
    let peer = pairing::Peer::of(&p);
    let (link, note) = pairing::link(
        matches!(kind, Kind::Phone),
        code,
        listen,
        url.as_deref(),
        peer,
    );
    match (link, kind) {
        (Some(link), Kind::Phone) => {
            let _ = writeln!(io.out, "\n{}{link}", qr(&link).map_err(CliError::Msg)?);
        }
        (Some(link), _) => {
            let _ = writeln!(io.out, "\n{link}\n");
        }
        (None, _) => {}
    }
    if !note.is_empty() {
        let _ = writeln!(io.out, "{note}");
    }
    Ok(())
}

/// Two modules per character, dark on light whatever the terminal's colors are.
fn qr(link: &str) -> Result<String, String> {
    let code = qrcodegen::QrCode::encode_text(link, qrcodegen::QrCodeEcc::Low)
        .map_err(|e| e.to_string())?;
    let (from, to) = (-2, code.size() + 2);
    let mut out = String::new();
    for y in (from..to).step_by(2) {
        out.push_str("\x1b[30;107m");
        for x in from..to {
            out.push(match (code.get_module(x, y), code.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    Ok(out)
}

/// A service file and how to load it.
struct Service {
    path: PathBuf,
    text: String,
    load: Vec<Vec<String>>,
    note: Option<&'static str>,
}

/// The environment a service runs the host with: an install made with overrides keeps them.
fn overrides() -> Vec<(&'static str, String)> {
    ["RECUR_DATA_DIR", "RECUR_WORKTREES_DIR"]
        .into_iter()
        .filter_map(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| (k, v))
        })
        .collect()
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_owned()).collect()
}

impl Service {
    fn new(listen: &Listen, system: bool) -> Result<Self, String> {
        let bin = host_binary()?;
        let mut exec = vec![bin.to_string_lossy().into_owned()];
        exec.extend(listen.args());
        let (path, env) = (service_path(system)?, overrides());
        if cfg!(target_os = "macos") {
            if system {
                return Err(
                    "--system is for Linux; on macOS the host runs as your launch agent".into(),
                );
            }
            let log = format!("{}/logs/host.out.log", paths::data_dir()?);
            let target = format!("gui/{}", rustix::process::getuid().as_raw());
            let file = path.to_string_lossy().into_owned();
            return Ok(Self {
                text: plist(&exec, &env, &log),
                load: vec![argv(&["launchctl", "bootstrap", &target, &file])],
                path,
                note: Some("It runs while you are logged in."),
            });
        }
        let user = system
            .then(|| {
                std::env::var("SUDO_USER")
                    .ok()
                    .filter(|u| !u.is_empty())
                    .ok_or("run `sudo recur host install --system` as the user the host is for")
            })
            .transpose()?;
        let scope: &[&str] = if system { &[] } else { &["--user"] };
        let systemctl = |rest: &[&str]| argv(&[&["systemctl"], scope, rest].concat());
        Ok(Self {
            text: unit(&exec, &env, user.as_deref()),
            load: vec![
                systemctl(&["daemon-reload"]),
                systemctl(&["enable", "--now", UNIT]),
            ],
            path,
            note: (!system)
                .then_some("To keep it running while you are logged out: loginctl enable-linger"),
        })
    }

    fn install(self, io: &mut Io) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(&self.path, &self.text)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        if cfg!(target_os = "macos") {
            // A loaded agent keeps the file it was loaded with, and bootstrapping it again fails.
            let target = format!("gui/{}/{LABEL}", rustix::process::getuid().as_raw());
            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
        }
        for cmd in &self.load {
            // bootout returns before the job is gone.
            let mut tries = if cfg!(target_os = "macos") { 10 } else { 1 };
            while let Err(e) = run_command(cmd) {
                tries -= 1;
                if tries == 0 {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let _ = writeln!(io.out, "installed {}", self.path.display());
        if let Some(note) = self.note {
            let _ = writeln!(io.out, "{note}");
        }
        Ok(())
    }
}

fn service_path(system: bool) -> Result<PathBuf, String> {
    let home = PathBuf::from(paths::user_home_dir()?);
    Ok(if cfg!(target_os = "macos") {
        home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
    } else if system {
        PathBuf::from("/etc/systemd/system").join(UNIT)
    } else {
        PathBuf::from(paths::user_config_dir()?)
            .join("systemd/user")
            .join(UNIT)
    })
}

fn uninstall(system: bool) -> Result<(), String> {
    let path = service_path(system)?;
    if !path.exists() {
        return Err(format!("{} is not installed", path.display()));
    }
    let remove = || std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()));
    if cfg!(target_os = "macos") {
        let target = format!("gui/{}/{LABEL}", rustix::process::getuid().as_raw());
        // Not loaded is fine: the file still goes.
        let _ = run_command(&argv(&["launchctl", "bootout", &target]));
        return remove();
    }
    let scope: &[&str] = if system { &[] } else { &["--user"] };
    let systemctl = |rest: &[&str]| run_command(&argv(&[&["systemctl"], scope, rest].concat()));
    systemctl(&["disable", "--now", UNIT])?;
    remove()?;
    systemctl(&["daemon-reload"])
}

fn run_command(cmd: &[String]) -> Result<(), String> {
    let status = Command::new(&cmd[0])
        .args(&cmd[1..])
        .status()
        .map_err(|e| format!("{}: {e}", cmd[0]))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{}` failed: {status}", cmd.join(" ")))
    }
}

/// `KillMode=control-group` takes the host's agents down with it. Its terminals are in the PTY
/// owner's own scope and stay.
fn unit(exec: &[String], env: &[(&str, String)], user: Option<&str>) -> String {
    let escape = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    };
    // ExecStart= expands `$` too.
    let exec: Vec<String> = exec
        .iter()
        .map(|a| format!("\"{}\"", escape(a).replace('$', "$$")))
        .collect();
    let mut out = String::from(
        "[Unit]\nDescription=Recur host\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\n",
    );
    if let Some(u) = user {
        let _ = writeln!(out, "User={u}");
    }
    for (k, v) in env {
        let _ = writeln!(out, "Environment=\"{k}={}\"", escape(v));
    }
    let _ = write!(
        out,
        "ExecStart={}\nRestart=on-failure\nRestartSec=5\nKillMode=control-group\nTimeoutStopSec=30\n\n[Install]\nWantedBy={}\n",
        exec.join(" "),
        if user.is_some() {
            "multi-user.target"
        } else {
            "default.target"
        }
    );
    out
}

/// launchd kills the job's process group when it stops (`AbandonProcessGroup` stays off).
fn plist(exec: &[String], env: &[(&str, String)], log: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let args: String = exec
        .iter()
        .map(|a| format!("\t\t<string>{}</string>\n", esc(a)))
        .collect();
    let mut vars = String::new();
    if !env.is_empty() {
        vars.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
        for (k, v) in env {
            let _ = writeln!(vars, "\t\t<key>{k}</key>\n\t\t<string>{}</string>", esc(v));
        }
        vars.push_str("\t</dict>\n");
    }
    let log = esc(log);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
{vars}	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>ExitTimeOut</key>
	<integer>30</integer>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_systemd_unit_kills_the_whole_cgroup() {
        let exec = argv(&["/opt/recur/recur-host", "--listen", "100.64.0.1:7391"]);
        let env = [("RECUR_DATA_DIR", "/srv/re cur/50%".to_owned())];
        assert_eq!(
            unit(&exec, &env, None),
            "[Unit]
Description=Recur host
After=network-online.target
Wants=network-online.target

[Service]
Environment=\"RECUR_DATA_DIR=/srv/re cur/50%%\"
ExecStart=\"/opt/recur/recur-host\" \"--listen\" \"100.64.0.1:7391\"
Restart=on-failure
RestartSec=5
KillMode=control-group
TimeoutStopSec=30

[Install]
WantedBy=default.target
"
        );
        let system = unit(&exec, &[], Some("josh"));
        assert!(system.contains("\nUser=josh\n") && system.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn a_launch_agent_is_a_valid_plist() {
        let exec = argv(&["/Applications/Recur.app/Contents/MacOS/recur-host"]);
        let env = [("RECUR_DATA_DIR", "/a&b".to_owned())];
        let text = plist(&exec, &env, "/tmp/<x>.log");
        assert!(text.contains("<string>/a&amp;b</string>"));
        assert!(text.contains("/tmp/&lt;x&gt;.log"));
        if cfg!(target_os = "macos") {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("x.plist");
            std::fs::write(&path, &text).unwrap();
            assert!(
                run_command(&argv(&["plutil", "-lint", "-s", &path.to_string_lossy()])).is_ok()
            );
        }
    }

    #[test]
    fn a_qr_code_has_a_quiet_zone() {
        let out = qr("https://mini.tail.ts.net/#ABCD-EFGH").unwrap();
        let first = out.lines().next().unwrap();
        assert!(first.trim_start_matches("\x1b[30;107m").starts_with("  "));
        assert!(out.contains('█'));
    }
}
