//! Sandboxes in Apple's `container` (github.com/apple/container, written against 1.7.1): Linux on a
//! Mac with Apple silicon and macOS 26, each container a small VM of its own. This Mac's, or one
//! reached by the system `ssh`, whose published ports are dialed over ssh.
//!
//! Laid out as Docker's (`docker.rs`): a box on a network of its own, its home in a volume, and a
//! gate on that network and on a NAT one, which relays the published port (loopback only) to the
//! host and lets requests to allowed domains out (`image/gate.mjs`). Unlike Docker's, the box's
//! network has the Mac on it (`--internal` is vmnet's host mode), so the box's own kernel closes
//! it to all but the gate (`image/fence.sh`, nftables). The box runs as root with KILL and
//! NET_ADMIN only; its user's processes have no capability, and setuid programs lose the bit at
//! each start, since `container` has no no-new-privileges. Something that becomes root in the box
//! some other way can open its network: Docker's is closed outside the box.

mod check;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::artifact::Artifact;
use crate::docker::{
    Stdin, Then, image_context, image_tag, place_script, tail, time, until_script,
};
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Result,
    Sandbox, Source, Spec, State, name_ok,
};
use crate::shell;
use crate::ssh::SshName;

const MANAGER: &str = "build.recur.manager";
const SANDBOX: &str = "build.recur.sandbox";
const USER: &str = "build.recur.label.";
/// Of a snapshot, which is a volume: what its boxes run.
const IMAGE: &str = "build.recur.image";
const LIMIT: Duration = Duration::from_secs(120);
const PROXY: &str = "http://gate:3128";
/// A little more than the box needs to end its host.
const STOP_SECONDS: &str = "40";
/// Where the installer and Homebrew put it; a login over ssh and an app have neither on `PATH`.
const PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// What Check tries the Mac with, pulled once: a few MB.
const PROBE: &str = "alpine:3.22";
/// Cloudflare's, for a Mac that has no IPv4 name server a VM can reach.
const FALLBACK_DNS: &str = "1.1.1.1";
/// Its names are at most 63 long: `recur-gate-<12>-` leaves this much of a box's.
const LONGEST_ID: usize = 39;

pub struct Apple {
    host: Host,
    /// Whose boxes these are.
    manager: String,
    image: Option<String>,
}

enum Host {
    Here,
    Ssh(SshName),
    #[cfg(test)]
    Fake(std::sync::Arc<fake::Fake>),
}

fn plain(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl Apple {
    /// `manager` tags everything made here, and only what has the tag is ever touched: its machine
    /// id will do. `ssh` is a Mac reached by the system `ssh` (`[user@]host[:port]` or a name of
    /// the ssh config); `None` is this one.
    pub fn new(ssh: Option<&str>, manager: &str) -> Result<Self> {
        let host = match ssh {
            None => Host::Here,
            Some(s) => Host::Ssh(SshName::parse(s).map_err(|e| Error::Rejected(e.to_string()))?),
        };
        Self::with(host, manager)
    }

    fn with(host: Host, manager: &str) -> Result<Self> {
        if !plain(manager) {
            return Err(Error::Rejected("not a valid Manager ID".into()));
        }
        Ok(Self {
            host,
            manager: manager.to_ascii_lowercase(),
            image: None,
        })
    }

    /// Builds the image with `artifact`'s host where there is none yet, and makes it the default.
    pub async fn build(&mut self, artifact: &Artifact) -> Result<String> {
        let image = self.image_of(artifact).await?;
        self.image = Some(image.clone());
        Ok(image)
    }

    /// What a person calls the Mac.
    fn at(&self) -> String {
        match &self.host {
            Host::Ssh(n) => n.to_string(),
            _ => check::HERE.to_owned(),
        }
    }

    fn short(&self) -> String {
        self.manager.chars().take(12).collect()
    }

    /// Recur's own images of this Manager: one tag a host.
    fn repository(&self) -> String {
        format!("recur-box-{}", self.short())
    }

    async fn image_of(&self, artifact: &Artifact) -> Result<String> {
        let image = format!("{}:{}", self.repository(), image_tag(artifact));
        match self.inspect("image", &image).await {
            Ok(_) => {}
            Err(Error::NotFound(_)) => {
                let dir = image_context(artifact).await?;
                let tar = dir.path().with_extension("tar");
                let made = tokio::process::Command::new("tar")
                    .arg("-cf")
                    .arg(&tar)
                    .arg("-C")
                    .arg(dir.path())
                    .arg(".")
                    .status()
                    .await;
                if !made.is_ok_and(|s| s.success()) {
                    return Err(Error::transient("the image's files could not be packed"));
                }
                // The folder must be on the Mac that builds, which may be another. Not `-q`, with
                // which 1.7.1's build never ends; what it printed is kept, and its end said.
                let script = r#"d=$(mktemp -d) && l=$(mktemp) && tar -xf - -C "$d" || exit 1
container build --dns "$2" --progress plain -t "$1" "$d" </dev/null >"$l" 2>&1; r=$?
[ $r -eq 0 ] || tail -n 25 "$l" >&2
rm -rf "$d" "$l"; exit $r"#;
                let stdin = Stdin {
                    head: b"",
                    then: Then::File(&tar),
                };
                let dns = self.resolver().await?.0;
                let args = ["-c", script, "sh", &image, &dns];
                let built = self.output("/bin/sh", &args, Some(stdin), LIMIT * 15).await;
                let _ = std::fs::remove_file(&tar);
                built?;
                self.forget_images(&image).await?;
            }
            Err(e) => return Err(e),
        }
        Ok(image)
    }

    /// The name server builds and gates are given, and whether it is the Mac's own: the one
    /// `container` gives its VMs (the vmnet gateway) may refuse them. The Mac's first IPv4 one
    /// that a VM can reach, or a public one.
    async fn resolver(&self) -> Result<(String, bool)> {
        let find = r#"scutil --dns | awk '$1 ~ /^nameserver\[/ { print $3 }'"#;
        let said = self.output("/bin/sh", &["-c", find], None, LIMIT).await?;
        let own = said
            .lines()
            .filter_map(|l| l.trim().parse::<Ipv4Addr>().ok())
            .find(|ip| !ip.is_loopback() && !ip.is_unspecified());
        Ok(match own {
            Some(ip) => (ip.to_string(), true),
            None => (FALLBACK_DNS.to_owned(), false),
        })
    }

    /// Whether a VM on `container`'s own network resolves names with what `container` gives it.
    async fn own_dns_works(&self) -> Result<bool> {
        let mine = format!("{MANAGER}={}", self.manager);
        let args = [
            "run",
            "--rm",
            "--network",
            "default",
            "-l",
            &mine,
            PROBE,
            "sh",
            "-c",
            "nslookup github.com >/dev/null",
        ];
        Ok(self.run(&args, None, LIMIT).await.is_ok())
    }

    /// Whether a port published on the Mac's loopback reaches its container. Apple's helper that
    /// relays it has to be allowed on the local network, and until it is it resets every
    /// connection (apple/container#1702).
    async fn publish_works(&self) -> Result<bool> {
        let probe = format!("recur-probe-{}", self.short());
        let _ = self.remove("container", &probe).await;
        let port = port(&probe, 0);
        let (mine, publish) = (
            format!("{MANAGER}={}", self.manager),
            format!("127.0.0.1:{port}:7000"),
        );
        let serve = "while :; do printf recur | nc -l -p 7000; done";
        let args = [
            "run", "-d", "--name", &probe, "-l", &mine, "-p", &publish, PROBE, "sh", "-c", serve,
        ];
        self.run(&args, None, LIMIT).await?;
        let mut works = false;
        // The helper holds a connection a second while nothing listens yet (apple/container#2545).
        for _ in 0..5 {
            if self.reaches(port).await {
                works = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.remove("container", &probe).await?;
        Ok(works)
    }

    /// Whether the Mac's loopback `port` answers `recur`.
    async fn reaches(&self, port: u16) -> bool {
        match &self.host {
            Host::Here => {
                let got = tokio::time::timeout(Duration::from_secs(3), async {
                    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
                    let mut b = Vec::new();
                    tokio::io::AsyncReadExt::read_to_end(&mut s, &mut b).await?;
                    std::io::Result::Ok(b)
                })
                .await;
                matches!(got, Ok(Ok(b)) if b == b"recur")
            }
            Host::Ssh(name) => name.exchange(port, b"").await.is_ok_and(|b| b == b"recur"),
            #[cfg(test)]
            Host::Fake(f) => f.state.lock().forwards,
        }
    }

    /// Images of this Manager's repository, newest first.
    async fn own_images(&self) -> Result<Vec<String>> {
        let all = self.json(&["image", "list", "--format", "json"]).await?;
        let prefix = format!("{}:", self.repository());
        let mut own: Vec<(String, String)> = all
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                let name = i["configuration"]["name"].as_str()?;
                let name = name.strip_prefix("docker.io/library/").unwrap_or(name);
                let tag = name.strip_prefix(&prefix)?;
                let ours = tag.len() == 16 && tag.bytes().all(|b| b.is_ascii_hexdigit());
                let at = i["configuration"]["creationDate"].as_str().unwrap_or("");
                ours.then(|| (at.to_owned(), name.to_owned()))
            })
            .collect();
        own.sort();
        Ok(own.into_iter().rev().map(|(_, n)| n).collect())
    }

    /// Removes the images of earlier versions. Those a box still has are refused, and stay.
    async fn forget_images(&self, current: &str) -> Result<()> {
        for old in self.own_images().await? {
            if old != current {
                let _ = self.run(&["image", "delete", &old], None, LIMIT).await;
            }
        }
        Ok(())
    }

    /// The newest of Recur's own images here, which gates run: a box's may be anybody's.
    async fn own_image(&self) -> Result<String> {
        let found = self.own_images().await?.into_iter().next();
        found.ok_or_else(|| Error::NotFound("Recur's image hasn't been built here yet".into()))
    }

    /// Whether an image has what a box runs.
    async fn check_image(&self, image: &str, own: &str) -> Result<()> {
        let mine = format!("{MANAGER}={}", self.manager);
        let test = "[ -f /opt/recur/fence.sh ] && [ -x /opt/recur/recur-host ] && command -v nft >/dev/null && id -u recur";
        let args = [
            "run",
            "--rm",
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            "-w",
            "/",
            "-l",
            &mine,
            image,
            "sh",
            "-c",
            test,
        ];
        match self.run(&args, None, LIMIT).await {
            Err(Error::Rejected(_) | Error::NotFound(_)) => Err(Error::Rejected(format!(
                "{image} can't run as a sandbox: it's missing /opt/recur or the recur user. Build it FROM {own} and keep the recur user and /opt/recur unchanged"
            ))),
            done => done.map(drop),
        }
    }

    /// The image a snapshot's box had. A volume without one is no snapshot.
    async fn image_of_snapshot(&self, snapshot: &str) -> Result<String> {
        if !snapshot.starts_with("recur-snap-") || !plain(snapshot) {
            return Err(Error::NotFound(format!("snapshot {snapshot:?} not found")));
        }
        let v = match self.inspect("volume", snapshot).await {
            Err(Error::NotFound(m)) => return Err(Error::Gone(m)),
            v => v?,
        };
        match v["configuration"]["labels"][IMAGE].as_str() {
            Some(image) => Ok(image.to_owned()),
            None => Err(Error::NotFound(format!("snapshot {snapshot:?} not found"))),
        }
    }

    /// Fills the volume `to` with a copy of `from`, or with the image's home folder: a new volume
    /// is an empty disk that root owns.
    async fn fill(&self, to: &str, from: Option<&str>, image: &str) -> Result<()> {
        let mine = format!("{MANAGER}={}", self.manager);
        let to = format!("{to}:/to");
        let from = from.map(|f| format!("{f}:/from:ro"));
        let mut args = vec!["run", "--rm", "--network", "none", "-l", &mine, "-v", &to];
        let script = match &from {
            Some(f) => {
                args.extend(["-v", f]);
                "cp -a /from/. /to/"
            }
            None => "cp -a /home/recur/. /to/ && chown recur:recur /to",
        };
        args.extend(["-u", "root", image, "sh", "-c", script]);
        self.run(&args, None, LIMIT * 5).await.map(drop)
    }

    fn name(&self, what: &str, id: &str) -> Result<String> {
        if !name_ok(id) || id.len() > LONGEST_ID {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        Ok(format!("recur-{what}-{}-{id}", self.short()))
    }

    fn outside(&self) -> String {
        format!("recur-out-{}", self.short())
    }

    /// `container <args>`'s standard output.
    async fn run(
        &self,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        limit: Duration,
    ) -> Result<String> {
        self.output("container", args, stdin, limit).await
    }

    async fn output(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        limit: Duration,
    ) -> Result<String> {
        let (out, err, code) = self.raw(program, args, stdin, limit).await?;
        match code {
            0 => Ok(out.trim().to_owned()),
            _ if err.trim().is_empty() => Err(self.sort(&out, code)),
            _ => Err(self.sort(&err, code)),
        }
    }

    async fn json(&self, args: &[&str]) -> Result<Value> {
        let out = self.run(args, None, LIMIT).await?;
        serde_json::from_str(&out).map_err(Error::transient)
    }

    fn sort(&self, said: &str, code: i32) -> Error {
        let at = self.at();
        match (&self.host, code) {
            (_, 127) => Error::Rejected(check::not_installed(&at)),
            (Host::Ssh(_), 255) => Error::transient(format!(
                "{}\n\n{at} did not answer over ssh. Check that `ssh {at}` works from a terminal.",
                said.trim()
            )),
            _ => check::sort(said, &at),
        }
    }

    async fn raw(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        limit: Duration,
    ) -> Result<(String, String, i32)> {
        let mut cmd = match &self.host {
            Host::Here => {
                let mut c = tokio::process::Command::new(program);
                c.args(args).env("PATH", PATH);
                c
            }
            Host::Ssh(name) => {
                let mut c = tokio::process::Command::new("ssh");
                c.args(name.argv(&remote(program, args)));
                c
            }
            #[cfg(test)]
            Host::Fake(f) => return f.run(program, args, stdin).await,
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| match (e.kind(), &self.host) {
                (std::io::ErrorKind::NotFound, Host::Here) => {
                    Error::Rejected(check::not_installed(check::HERE))
                }
                (std::io::ErrorKind::NotFound, _) => {
                    Error::Rejected("ssh isn't on this Mac's PATH".into())
                }
                _ => Error::transient(e),
            })?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(mut to), Some(out), Some(err)) = pipes else {
            return Err(Error::transient("couldn't open pipes to container"));
        };
        let feed = async move {
            // Its end is why a write fails, and it says so itself.
            if let Some(s) = stdin {
                let _ = to.write_all(s.head).await;
                let _ = match s.then {
                    Then::Bytes(b) => to.write_all(b).await,
                    Then::File(p) => match tokio::fs::File::open(p).await {
                        Ok(mut f) => tokio::io::copy(&mut f, &mut to).await.map(|_| ()),
                        Err(e) => Err(e),
                    },
                };
            }
        };
        let work = async {
            let ((), out, err) = tokio::join!(feed, tail(out), tail(err));
            let status = child.wait().await.map_err(Error::transient)?;
            Ok((out, err, status.code().unwrap_or(-1)))
        };
        match tokio::time::timeout(limit, work).await {
            Ok(done) => done,
            Err(_) => Err(Error::transient(format!(
                "container didn't respond within {} seconds",
                limit.as_secs()
            ))),
        }
    }

    /// What `container [<kind>] inspect` says of one thing of this Manager's.
    async fn inspect(&self, kind: &str, name: &str) -> Result<Value> {
        let args: &[&str] = match kind {
            "container" => &["inspect", name],
            kind => &[kind, "inspect", name],
        };
        let mut all = match self.json(args).await? {
            Value::Array(all) => all,
            _ => Vec::new(),
        };
        let Some(one) = all.pop() else {
            return Err(Error::NotFound(format!("{kind} {name} not found")));
        };
        if kind != "image" && one["configuration"]["labels"][MANAGER] != *self.manager {
            return Err(Error::Rejected(format!(
                "{name} belongs to another Manager"
            )));
        }
        Ok(one)
    }

    /// Runs `container <args>` that makes `name`, unless it is there.
    async fn ensure(&self, kind: &str, name: &str, args: &[&str]) -> Result<()> {
        match self.inspect(kind, name).await {
            Err(Error::NotFound(_)) => {}
            found => return found.map(drop),
        }
        match self.run(args, None, LIMIT).await {
            // Another call of this one made it in between.
            Err(Error::Rejected(m)) if m.contains("already exist") => {
                self.inspect(kind, name).await.map(drop)
            }
            done => done.map(drop),
        }
    }

    /// Everything of a box, in an order in which half of it is found and gone on with. It is
    /// called only while the box's container is not there, so the home is filled again too.
    async fn make(&self, spec: &Spec, image: &str, from: Option<&str>) -> Result<()> {
        let id = &*spec.name;
        let name = |what| self.name(what, id);
        let (bx, net, home, rule) = (name("box")?, name("net")?, name("home")?, name("rule")?);
        let out = self.outside();
        let mine = format!("{MANAGER}={}", self.manager);
        let tag = format!("{SANDBOX}={id}");
        let labels = ["--label", &mine, "--label", &tag];

        let args = ["network", "create", "--label", &mine, &out];
        self.ensure("network", &out, &args).await?;
        // Host-only: no way out, and the Mac on it, which the box's own rule keeps it from.
        let args = [&["network", "create", "--internal"], &labels[..], &[&net]].concat();
        self.ensure("network", &net, &args).await?;
        for v in [&home, &rule] {
            let args = [&["volume", "create"], &labels[..], &[v.as_str()]].concat();
            self.ensure("volume", v, &args).await?;
        }
        self.fill(&home, from, image).await?;

        let (cpus, memory) = (
            spec.size.cpus.to_string(),
            format!("{}M", spec.size.memory_mb),
        );
        let home = format!("{home}:/home/recur");
        let mut args: Vec<String> = [
            "create",
            "--name",
            &bx,
            "-l",
            &mine,
            "-l",
            &tag,
            "--network",
            &net,
            "--no-dns",
            "--init",
            // Root has no DAC_OVERRIDE to enter its user's home, which vminitd does after it
            // dropped capabilities.
            "-w",
            "/",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "KILL",
            "--cap-add",
            "NET_ADMIN",
            "--cpus",
            &cpus,
            "--memory",
            &memory,
            "-v",
            &home,
            "-e",
            "NODE_USE_ENV_PROXY=1",
        ]
        .map(str::to_owned)
        .into();
        for k in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            args.extend(["-e".into(), format!("{k}={PROXY}")]);
        }
        for k in ["NO_PROXY", "no_proxy"] {
            args.extend(["-e".into(), format!("{k}=localhost,127.0.0.1,::1")]);
        }
        for (k, v) in &spec.env {
            args.extend(["-e".into(), format!("{k}={v}")]);
        }
        for (k, v) in &spec.labels {
            args.extend(["-l".into(), format!("{USER}{k}={v}")]);
        }
        let secs = spec.max_run.as_secs().to_string();
        args.extend([image, "sh", "/opt/recur/fence.sh", &secs].map(str::to_owned));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.ensure("container", &bx, &args).await
    }

    /// The gate, publishing on the loopback port of its `attempt`th choice.
    async fn create_gate(&self, id: &str, own: &str, dns: &str, attempt: u32) -> Result<()> {
        let (gate, net) = (self.name("gate", id)?, self.name("net", id)?);
        let (mine, tag) = (
            format!("{MANAGER}={}", self.manager),
            format!("{SANDBOX}={id}"),
        );
        let rule = format!("{}:/gate", self.name("rule", id)?);
        let publish = format!("127.0.0.1:{}:7000", port(&gate, attempt));
        let out = self.outside();
        // The NAT network first: its address is what the published port goes to.
        let args = [
            "create",
            "--name",
            &gate,
            "-l",
            &mine,
            "-l",
            &tag,
            "--network",
            &out,
            "--network",
            &net,
            "--cap-drop",
            "ALL",
            "--read-only",
            "-w",
            "/",
            "-u",
            "recur",
            "--cpus",
            "1",
            "--memory",
            "256M",
            "--dns",
            dns,
            "-v",
            &rule,
            "-p",
            &publish,
            own,
            "node",
            "/opt/recur/gate.mjs",
        ];
        self.ensure("container", &gate, &args).await
    }

    async fn start(&self, id: &str, run: Duration) -> Result<()> {
        let (gate, bx, net) = (
            self.name("gate", id)?,
            self.name("box", id)?,
            self.name("net", id)?,
        );
        // Started without its volume, a container would get an empty one.
        for v in ["home", "rule"] {
            match self.inspect("volume", &self.name(v, id)?).await {
                Err(Error::NotFound(_)) => {
                    return Err(Error::Gone(format!("{id}'s disk no longer exists")));
                }
                found => found?,
            };
        }
        self.start_gate(id, &gate).await?;
        self.run(&["start", &bx], None, LIMIT).await?;
        // Addresses change with each start.
        let (at_gate, at_box) = (
            self.address(&gate, &net).await?,
            self.address(&bx, &net).await?,
        );
        self.fence(id, at_gate).await?;
        let script = "umask 022; cat > /gate/box.new && mv /gate/box.new /gate/box";
        let text = at_box.to_string();
        self.write(&gate, script, text.as_bytes()).await?;
        self.until(id, SystemTime::now() + run, true)
            .await
            .map(|_| ())
    }

    /// Starts the gate, choosing another port while its own is taken on the Mac.
    /// Makes the gate again and starts it, unless it runs: the name server is the one of the
    /// network the Mac is on now, and the image the newest. It chooses another port while its own
    /// is taken.
    async fn start_gate(&self, id: &str, gate: &str) -> Result<()> {
        match self.inspect("container", gate).await {
            Ok(c) if c["status"]["state"] == "running" => return Ok(()),
            Err(Error::NotFound(_)) => {}
            found => {
                found?;
                self.remove("container", gate).await?;
            }
        }
        let (own, dns) = (self.own_image().await?, self.resolver().await?.0);
        for attempt in 0..5 {
            self.create_gate(id, &own, &dns, attempt).await?;
            match self.run(&["start", gate], None, LIMIT).await {
                Err(e) if e.to_string().contains("already in use") => {
                    self.remove("container", gate).await?;
                }
                done => return done.map(drop),
            }
        }
        Err(Error::transient(format!(
            "{} has no free port for {id}",
            self.at()
        )))
    }

    /// `name`'s address on the network `net`.
    async fn address(&self, name: &str, net: &str) -> Result<Ipv4Addr> {
        let c = self.inspect("container", name).await?;
        let on = c["status"]["networks"].as_array().into_iter().flatten();
        let found = on
            .filter(|n| n["network"] == net)
            .find_map(|n| n["ipv4Address"].as_str()?.split('/').next()?.parse().ok());
        found.ok_or_else(|| Error::transient(format!("{name} has no address yet")))
    }

    /// Lets the box reach its gate's proxy, and the gate its host, and nothing else.
    async fn fence(&self, id: &str, gate: Ipv4Addr) -> Result<()> {
        let script = format!(
            r#"i=0; while [ ! -e /run/recur/closed ] && [ $i -lt 100 ]; do i=$((i+1)); sleep 0.1; done
[ -e /run/recur/closed ] || {{ echo "the box's network was not closed"; exit 1; }}
nft -f - <<EOF || exit 1
flush chain inet recur gate_out
flush chain inet recur gate_in
add rule inet recur gate_out ip daddr {gate} tcp dport 3128 accept
add rule inet recur gate_out ip daddr {gate} tcp sport 7391 accept
add rule inet recur gate_in ip saddr {gate} tcp sport 3128 accept
add rule inet recur gate_in ip saddr {gate} tcp dport 7391 accept
EOF
{{ grep -v ' gate$' /etc/hosts; echo '{gate} gate'; }} > /run/recur/hosts && cat /run/recur/hosts > /etc/hosts"#
        );
        let (out, code) = self
            .script(id, &script, Then::Bytes(b""), true, LIMIT)
            .await?;
        match code {
            0 => Ok(()),
            _ => Err(Error::Rejected(format!(
                "the box's network could not be closed: {}",
                out.trim()
            ))),
        }
    }

    /// Writes `text` with `script` in the gate, as root: the volume is not its user's.
    async fn write(&self, gate: &str, script: &str, text: &[u8]) -> Result<()> {
        let stdin = Stdin {
            head: b"",
            then: Then::Bytes(text),
        };
        let args = ["exec", "-i", "-u", "root", gate, "sh", "-c", script];
        self.run(&args, Some(stdin), LIMIT).await.map(drop)
    }

    /// Moves the end of a running box to `at`, or only later.
    async fn until(&self, id: &str, at: SystemTime, earlier: bool) -> Result<SystemTime> {
        let bx = self.name("box", id)?;
        let script = until_script(at, earlier);
        let args = ["exec", "-u", "root", &bx, "sh", "-c", &script];
        let out = self.run(&args, None, LIMIT).await?;
        time(&out).ok_or_else(|| Error::transient("couldn't read the sandbox's end time"))
    }

    async fn rule(&self, id: &str, network: &Network) -> Result<()> {
        let gate = self.name("gate", id)?;
        let list = match &network.access {
            Access::Closed => Vec::new(),
            Access::Only(d) => d.clone(),
            Access::Open => vec!["*".to_owned()],
        };
        let text = serde_json::json!(list).to_string();
        let script = "umask 022; cat > /gate/rule.new && mv /gate/rule.new /gate/rule";
        self.write(&gate, script, text.as_bytes()).await
    }

    async fn remove(&self, kind: &str, name: &str) -> Result<()> {
        match self.inspect(kind, name).await {
            Err(Error::NotFound(_)) => return Ok(()),
            found => found?,
        };
        let args: &[&str] = match kind {
            "container" => &["delete", "--force", name],
            kind => &[kind, "delete", name],
        };
        match self.run(args, None, LIMIT).await {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(drop),
        }
    }

    fn sandbox(&self, id: &str, container: &Value, disk: bool) -> Sandbox {
        let state = match container["status"]["state"].as_str().unwrap_or_default() {
            _ if !disk => State::Lost,
            "running" => State::Running,
            "stopping" => State::Stopping,
            "unknown" => State::Starting,
            _ => State::Asleep,
        };
        let labels = container["configuration"]["labels"].as_object();
        let labels = labels
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.strip_prefix(USER)?.to_owned(), v.as_str()?.to_owned())));
        Sandbox {
            id: id.to_owned(),
            state,
            expires: None,
            labels: labels.collect(),
        }
    }

    /// Containers or volumes of this Manager, with the sandbox each belongs to.
    async fn tagged(&self, kind: &str) -> Result<Vec<(String, String, Value)>> {
        let args: &[&str] = match kind {
            "container" => &["list", "--all", "--format", "json"],
            kind => &[kind, "list", "--format", "json"],
        };
        let all = self.json(args).await?;
        let mine = |c: &Value| c["configuration"]["labels"][MANAGER] == *self.manager;
        Ok(all
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| mine(c))
            .filter_map(|c| {
                let name = c["id"].as_str()?.to_owned();
                let id = c["configuration"]["labels"][SANDBOX].as_str()?.to_owned();
                Some((name, id, c.clone()))
            })
            .collect())
    }

    /// Runs `script` in the box with `then` as its standard input.
    async fn script(
        &self,
        id: &str,
        script: &str,
        then: Then<'_>,
        root: bool,
        limit: Duration,
    ) -> Result<(String, i32)> {
        let bx = self.name("box", id)?;
        let script = shell::whole(&format!("{{ {script}\n}} 2>&1"));
        let command = shell::run_stdin(script.len());
        let stdin = Stdin {
            head: script.as_bytes(),
            then,
        };
        let (user, dir) = if root {
            ("root", "/")
        } else {
            ("recur", "/home/recur")
        };
        let args = [
            "exec", "-i", "-u", user, "-w", dir, &bx, "/bin/sh", "-c", &command,
        ];
        let (out, err, code) = self.raw("container", &args, Some(stdin), limit).await?;
        // The script has no standard error: that is `container`'s own, which did not run it.
        if code != 0 && out.is_empty() && !err.trim().is_empty() {
            return Err(self.sort(&err, code));
        }
        Ok((out, code))
    }

    async fn place(&self, id: &str, path: &str, mode: u32, then: Then<'_>, len: u64) -> Result<()> {
        let (script, undo) = place_script(path, mode, len)?;
        let (out, code) = self.script(id, &script, then, false, LIMIT * 5).await?;
        match code {
            0 => Ok(()),
            _ => {
                let _ = self.script(id, &undo, Then::Bytes(b""), false, LIMIT).await;
                Err(match self.sort(&out, code) {
                    // A short copy with nothing said: the connection ended.
                    Error::Rejected(m) if m.is_empty() => Error::transient("the copy was cut off"),
                    e => e,
                })
            }
        }
    }
}

/// `program` with `args` as a login shell there runs it: sh, zsh, bash and fish read it alike.
fn remote(program: &str, args: &[&str]) -> String {
    let words = std::iter::once(program).chain(args.iter().copied());
    let words: Vec<String> = words.map(shell::quote).collect();
    format!("exec env PATH={PATH} {}", words.join(" "))
}

/// The loopback port a gate publishes on: one of a box's own, and another while it is taken.
fn port(gate: &str, attempt: u32) -> u16 {
    let h = Sha256::digest(gate.as_bytes());
    let h = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
    (20_000 + (h.wrapping_add(attempt.wrapping_mul(7919))) % 40_000) as u16
}

fn label_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b))
        && !k.starts_with(['-', '.'])
        && !k.ends_with(['-', '.'])
}

#[async_trait]
impl Driver for Apple {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: false,
            keeps_disk: true,
            max_run: None,
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            wakes_on_dial: false,
            snapshots: true,
            stops_when_done: true,
        }
    }

    async fn check(&self) -> Result<Account> {
        let facts = "sw_vers -productVersion && uname -m && sysctl -n machdep.cpu.brand_string";
        let at = self.at();
        let said = match self.output("/bin/sh", &["-c", facts], None, LIMIT).await {
            Err(Error::Rejected(_) | Error::NotFound(_)) => {
                return Err(Error::Rejected(check::not_a_mac(&at)));
            }
            said => said?,
        };
        let mac = check::Mac::parse(&said);
        mac.fits(&at).map_err(Error::Rejected)?;
        let version = self
            .json(&["system", "version", "--format", "json"])
            .await?;
        let version = version[0]["version"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        check::version_fits(&version, &at).map_err(Error::Rejected)?;
        let (out, _, _) = self
            .raw(
                "container",
                &["system", "status", "--format", "json"],
                None,
                LIMIT,
            )
            .await?;
        let status: Value = serde_json::from_str(out.trim()).unwrap_or_default();
        if status["status"] != "running" {
            return Err(Error::transient(check::not_running(&at)));
        }
        let running = self.list().await?;
        if !self.publish_works().await? {
            return Err(Error::Rejected(check::not_allowed(&at)));
        }
        let (dns, own) = self.resolver().await?;
        let names = check::names(&at, &dns, own, self.own_dns_works().await?);
        Ok(Account {
            name: format!(
                "Apple container {version} on {at}: macOS {}, {}. {names}",
                mac.os, mac.chip
            ),
            arch: "arm64",
            running: running.iter().filter(|s| s.state == State::Running).count(),
            max_running: None,
            prices: Vec::new(),
            no_vms: false,
            prices_url: "",
        })
    }

    async fn source(&self, artifact: &Artifact) -> Result<Source> {
        self.image_of(artifact).await.map(Source::Image)
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        if spec.name.len() > LONGEST_ID {
            return Err(Error::Rejected(format!(
                "a box's name is at most {LONGEST_ID} characters with Apple container"
            )));
        }
        if !spec.labels.iter().all(|(k, _)| label_key(k)) {
            return Err(Error::Rejected(
                "a label's name is lowercase letters, digits, . and - with Apple container".into(),
            ));
        }
        let (image, from) = match (&spec.source, &self.image) {
            (Source::Image(i), _) if !i.is_empty() && !i.starts_with('-') => (i.clone(), None),
            (Source::Default, Some(i)) => (i.clone(), None),
            (Source::Default, None) => {
                return Err(Error::NotFound("the image was not built".into()));
            }
            (Source::Snapshot(s), _) => (self.image_of_snapshot(s).await?, Some(s.as_str())),
            _ => return Err(Error::Rejected("not an image".into())),
        };
        let id = &*spec.name;
        match self.inspect("container", &self.name("box", id)?).await {
            Ok(c) if c["status"]["state"] == "running" => return self.describe(id).await,
            Ok(_) => {}
            Err(Error::NotFound(_)) => {
                self.inspect("image", &image).await?;
                let own = self.own_image().await?;
                if image != own {
                    self.check_image(&image, &own).await?;
                }
                let made = self.make(spec, &image, from).await;
                // Another call of this one is at it.
                made.map_err(|e| match e {
                    Error::NotFound(m) => Error::transient(m),
                    e => e,
                })?;
            }
            Err(e) => return Err(e),
        }
        self.start(id, spec.max_run).await?;
        self.rule(id, &spec.network).await?;
        self.describe(id).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        let bx = self.name("box", id)?;
        let c = self.inspect("container", &bx).await?;
        let disk = match self.inspect("volume", &self.name("home", id)?).await {
            Ok(_) => true,
            Err(Error::NotFound(_)) => false,
            Err(e) => return Err(e),
        };
        let mut s = self.sandbox(id, &c, disk);
        if s.state == State::Running {
            let args = ["exec", &bx, "cat", "/run/recur/until"];
            s.expires = match self.run(&args, None, LIMIT).await {
                Ok(t) => time(&t),
                Err(_) => None,
            };
        }
        Ok(s)
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let mut out = Vec::new();
        let volumes = self.tagged("volume").await?;
        let home = |id: &str| self.name("home", id).ok();
        for (name, id, c) in self.tagged("container").await? {
            if self.name("box", &id).ok().as_ref() == Some(&name) {
                let disk = volumes
                    .iter()
                    .any(|(v, _, _)| Some(v) == home(&id).as_ref());
                out.push(self.sandbox(&id, &c, disk));
            }
        }
        // A container that is gone, or was never made: creating it again finds its disk.
        for (name, id, _) in volumes {
            if home(&id).as_ref() == Some(&name) && !out.iter().any(|s| s.id == id) {
                out.push(Sandbox {
                    id,
                    state: State::Asleep,
                    expires: None,
                    labels: Vec::new(),
                });
            }
        }
        Ok(out)
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        self.until(id, SystemTime::now() + by, false).await
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let (bx, gate) = (self.name("box", id)?, self.name("gate", id)?);
        self.inspect("container", &bx).await?;
        self.run(&["stop", "-t", STOP_SECONDS, &bx], None, LIMIT)
            .await?;
        match self.run(&["stop", "-t", "2", &gate], None, LIMIT).await {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(drop),
        }
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let bx = self.name("box", id)?;
        self.inspect("container", &bx).await?;
        self.start(id, run).await?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        for (kind, what) in [
            ("container", "box"),
            ("container", "gate"),
            ("volume", "home"),
            ("volume", "rule"),
            ("network", "net"),
        ] {
            self.remove(kind, &self.name(what, id)?).await?;
        }
        // Until the last of them is gone others use it.
        match self.remove("network", &self.outside()).await {
            Err(Error::Transient { .. } | Error::Rejected(_)) => Ok(()),
            done => done,
        }
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let gate = self.name("gate", id)?;
        let c = self.inspect("container", &gate).await?;
        if c["status"]["state"] != "running" {
            return Err(Error::transient(format!("{id} does not run")));
        }
        let port = c["configuration"]["publishedPorts"][0]["hostPort"].as_u64();
        let port = port
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| Error::transient(format!("{id} has no published port")))?;
        let address = match &self.host {
            Host::Ssh(name) => name
                .address(port)
                .map_err(|e| Error::Rejected(e.to_string()))?,
            _ => format!("ws://127.0.0.1:{port}"),
        };
        Ok(Dial {
            address,
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        self.inspect("container", &self.name("gate", id)?).await?;
        self.rule(id, network).await
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        let c = self.inspect("container", &self.name("box", id)?).await?;
        let image = c["configuration"]["image"]["reference"]
            .as_str()
            .unwrap_or_default();
        let image = image
            .strip_prefix("docker.io/library/")
            .unwrap_or(image)
            .to_owned();
        // Stopped, so that the copy is of one moment.
        self.sleep(id).await?;
        let mut b = [0; 8];
        getrandom::fill(&mut b).map_err(Error::transient)?;
        let volume = format!("recur-snap-{}-{}", self.short(), recur_base::hex(b));
        let mine = format!("{MANAGER}={}", self.manager);
        let of = format!("{IMAGE}={image}");
        let args = [
            "volume", "create", "--label", &mine, "--label", &of, &volume,
        ];
        self.run(&args, None, LIMIT).await?;
        match self
            .fill(&volume, Some(&self.name("home", id)?), &image)
            .await
        {
            Ok(()) => Ok(volume),
            Err(e) => {
                let _ = self.remove("volume", &volume).await;
                Err(e)
            }
        }
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        match self.image_of_snapshot(snapshot).await {
            Ok(_) => self.remove("volume", snapshot).await,
            Err(Error::NotFound(_) | Error::Gone(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let then = Then::Bytes(b"");
        let (text, code) = self
            .script(id, exec.script, then, exec.root, exec.limit)
            .await?;
        Ok(Output::last(code, &text))
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        for f in files {
            let then = Then::Bytes(&f.content);
            self.place(id, &f.path, f.mode, then, f.content.len() as u64)
                .await?;
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let len = std::fs::metadata(from).map_err(Error::transient)?.len();
        self.place(id, path, 0o600, Then::File(from), len).await
    }
}
