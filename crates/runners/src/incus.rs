//! Sandboxes in Incus on a server of the person's own, through `incus` run there over their ssh.
//!
//! Incus's own HTTPS port is never opened: every call is one `incus` command over ssh, as the user
//! signs in there, so the server needs nothing but Incus and that user in `incus-admin`, and what
//! Recur runs is what a person could type. Forwarding the unix socket instead would need an `incus`
//! client on this machine and a socket path that differs by distribution.
//!
//! A box is a container (or a VM) on a bridge of its own, which has no NAT, no DNS, no route out
//! and an ACL that allows the box its gate's proxy port and the gate the box's host, and nothing
//! else: Incus applies a bridge's ACL where the bridge meets the server, and inside the bridge too
//! where the server filters bridged traffic (`br_netfilter`), so the box reaches neither the
//! server, its LAN nor another bridge. A second container, its gate, is on
//! that bridge and on one with NAT, whose ACL refuses private addresses and whose NICs do not see
//! each other. The gate lets requests to allowed domains out (`image/gate.mjs`), and a proxy
//! device publishes its port to the box's host on the server's loopback, which is dialed over ssh.
//! The box stops itself at its time (`image/box.sh`, run by systemd).
//!
//! Sleep is `incus stop`, not `pause`: a frozen box would hold its memory on the server for as
//! long as it sleeps, and Recur's host is made to start again.
//!
//! Modeled on Incus 6.0.4 (Debian 13's), the LTS that Ubuntu 24.04 has too.

#[cfg(test)]
mod fake;
pub mod setup;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::artifact::Artifact;
use crate::docker::{Stdin, Then, tail, time};
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Result,
    Sandbox, Source, Spec, State, name_ok,
};
use crate::shell;
use crate::ssh::{SshError, SshName};

const MANAGER: &str = "user.recur.manager";
const SANDBOX: &str = "user.recur.sandbox";
const USER: &str = "user.recur.label.";
/// Of an image: whose it is. Images have properties, not `user.*` keys.
const OWNER: &str = "recur.manager";
const LIMIT: Duration = Duration::from_secs(120);
/// What Recur's own image is made from.
const BASE: &str = "images:debian/13";
/// Where a published port is looked for on the server's loopback.
const PORTS: std::ops::Range<u16> = 20000..60000;
/// Private, shared and local IPv4: what a gate never reaches directly.
const PRIVATE: &str =
    "0.0.0.0/8,10.0.0.0/8,100.64.0.0/10,127.0.0.0/8,169.254.0.0/16,172.16.0.0/12,192.168.0.0/16";

/// How `incus` is reached.
#[async_trait]
pub(crate) trait Server: Send + Sync {
    /// Runs `incus args` there.
    async fn incus(&self, args: &[&str], stdin: Option<Stdin<'_>>, limit: Duration) -> Result<Ran>;

    /// Where a port on its loopback is dialed.
    fn address(&self, port: u16) -> Result<String>;

    /// For messages.
    fn name(&self) -> String;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ran {
    pub out: String,
    pub err: String,
    pub code: i32,
}

/// `incus` over the system `ssh`, with the user's own config and agent.
struct Ssh(SshName);

#[async_trait]
impl Server for Ssh {
    async fn incus(&self, args: &[&str], stdin: Option<Stdin<'_>>, limit: Duration) -> Result<Ran> {
        let mut line = String::from(
            "PATH=\"$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\" LC_ALL=C; export PATH LC_ALL\nexec incus",
        );
        for a in args {
            line.push(' ');
            line.push_str(&shell::quote(a));
        }
        let script = shell::whole(&line);
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(self.0.to_run(shell::run_stdin(script.len())));
        let ran = pipe(cmd, script.as_bytes(), stdin, limit).await?;
        if ran.code == 255 && ran.out.is_empty() {
            let said = SshError::Connection(ran.err.trim().to_owned());
            let next = said.next_step(&self.0, "this computer").unwrap_or_default();
            return Err(Error::transient(format!("{said}\n\n{next}")));
        }
        if ran.code == 127 && ran.err.contains("incus") {
            return Err(Error::Rejected(format!(
                "{}\n\nIncus is not installed on {}, or not on the PATH ssh commands get there. Set it up with Install below, or install it there with `sudo apt install incus`, then Check again.",
                ran.err.trim(),
                self.0
            )));
        }
        Ok(ran)
    }

    fn address(&self, port: u16) -> Result<String> {
        self.0
            .address(port)
            .map_err(|e| Error::Rejected(e.to_string()))
    }

    fn name(&self) -> String {
        self.0.to_string()
    }
}

/// Runs `cmd` with `head`, then `stdin`, as its input.
pub(crate) async fn pipe(
    mut cmd: tokio::process::Command,
    head: &[u8],
    stdin: Option<Stdin<'_>>,
    limit: Duration,
) -> Result<Ran> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::Rejected("ssh isn't on this machine's PATH".into())
            }
            _ => Error::transient(e),
        })?;
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(mut to), Some(out), Some(err)) = pipes else {
        return Err(Error::transient("couldn't open pipes to ssh"));
    };
    let feed = async move {
        // Its end is why a write fails, and it says so itself.
        if to.write_all(head).await.is_err() {
            return;
        }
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
        Ok(Ran {
            out,
            err,
            code: status.code().unwrap_or(-1),
        })
    };
    match tokio::time::timeout(limit, work).await {
        Ok(done) => done,
        Err(_) => Err(Error::transient(format!(
            "the server didn't respond within {} seconds",
            limit.as_secs()
        ))),
    }
}

pub struct Incus {
    server: Arc<dyn Server>,
    /// Whose boxes these are.
    manager: String,
    image: Option<String>,
}

pub(crate) fn hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
        h.update([0]);
    }
    recur_base::hex(h.finalize())
}

impl Incus {
    /// `ssh` is `[user@]host[:port]` or an alias of the ssh config. `manager` tags everything made
    /// there, and only what has the tag is ever touched: its machine id will do.
    pub fn new(ssh: &str, manager: &str) -> Result<Self> {
        let name = SshName::parse(ssh).map_err(|e| Error::Rejected(e.to_string()))?;
        Self::with(Arc::new(Ssh(name)), manager)
    }

    pub(crate) fn with(server: Arc<dyn Server>, manager: &str) -> Result<Self> {
        let plain = manager.starts_with(|c: char| c.is_ascii_alphanumeric())
            && manager
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !plain {
            return Err(Error::Rejected("not a valid Manager ID".into()));
        }
        Ok(Self {
            server,
            manager: manager.to_ascii_lowercase(),
            image: None,
        })
    }

    /// Builds the image with `artifact`'s host where there is none yet, and makes it the default.
    pub async fn build(&mut self, artifact: &Artifact) -> Result<String> {
        let image = self.own_image(Some(artifact)).await?;
        self.image = Some(image.clone());
        Ok(image)
    }

    fn mine(&self) -> String {
        hash(&[self.manager.as_bytes()])[..12].to_owned()
    }

    /// Instance and network names are short in Incus (63, and 15 for a bridge), so a box's are a
    /// hash of its Manager and id; its keys say whose it is.
    fn names(&self, id: &str) -> Result<Names> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        let h = &hash(&[self.manager.as_bytes(), id.as_bytes()])[..12];
        Ok(Names {
            bx: format!("recur-{h}"),
            gate: format!("recur-{h}-gate"),
            net: format!("rb-{h}"),
            acl: format!("recur-{h}"),
        })
    }

    fn out(&self) -> String {
        format!("ro-{}", self.mine())
    }

    fn acl(&self, what: &str) -> String {
        format!("recur-{}-{what}", self.mine())
    }

    async fn incus(&self, args: &[&str], limit: Duration) -> Result<String> {
        let ran = self.server.incus(args, None, limit).await?;
        match ran.code {
            0 => Ok(ran.out.trim().to_owned()),
            _ => Err(sort(&ran.err, &self.server.name())),
        }
    }

    async fn query(&self, path: &str) -> Result<Value> {
        let out = self.incus(&["query", path], LIMIT).await?;
        serde_json::from_str(&out).map_err(Error::transient)
    }

    /// An instance of this Manager's.
    async fn instance(&self, name: &str) -> Result<Value> {
        let i = self.query(&format!("/1.0/instances/{name}")).await?;
        match i["config"][MANAGER] == *self.manager {
            true => Ok(i),
            false => Err(Error::Rejected(format!(
                "{name} belongs to another Manager"
            ))),
        }
    }

    /// Runs `args`; what is there already is done.
    async fn make(&self, args: &[&str]) -> Result<()> {
        match self.incus(args, LIMIT * 2).await {
            // An instance says so in its database's words.
            Err(Error::Rejected(m))
                if m.contains("already exists") || m.contains("UNIQUE constraint failed") =>
            {
                Ok(())
            }
            done => done.map(drop),
        }
    }

    /// Runs `args`; what is not there is done.
    async fn unmake(&self, args: &[&str]) -> Result<()> {
        match self.incus(args, LIMIT).await {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(drop),
        }
    }

    /// The network that gates and builds reach the internet on, and the ACLs.
    async fn ensure_shared(&self) -> Result<()> {
        let tag = format!("{MANAGER}={}", self.manager);
        let (out, open) = (self.out(), self.acl("out"));
        self.make(&["network", "acl", "create", &open, &tag])
            .await?;
        let rules = self.query(&format!("/1.0/network-acls/{open}")).await?;
        if rules["egress"].as_array().is_none_or(Vec::is_empty) {
            let reject = format!("destination={PRIVATE}");
            let add = ["network", "acl", "rule", "add", &open, "egress"];
            let rules: [&[&str]; 3] = [
                &["action=reject", &reject],
                &["action=allow", "protocol=tcp"],
                &["action=allow", "protocol=udp", "destination_port=53"],
            ];
            for rule in rules {
                self.incus(&[&add[..], rule].concat(), LIMIT).await?;
            }
        }
        let acls = format!("security.acls={open}");
        let args = [
            "network",
            "create",
            &out,
            "ipv4.address=auto",
            "ipv4.nat=true",
            "ipv6.address=none",
            &acls,
            &tag,
        ];
        self.make(&args).await
    }

    /// Recur's own image, built where it is not there yet. With `artifact` it has that host in it.
    async fn own_image(&self, artifact: Option<&Artifact>) -> Result<String> {
        const SCRIPT: &str = include_str!("../image/incus.sh");
        const BOX: &str = include_str!("../image/box.sh");
        const GATE: &str = include_str!("../image/gate.mjs");
        let sha = artifact.map_or("", |a| &a.sha512);
        let (kind, vm) = match artifact {
            Some(_) => ("box", false),
            None => ("vm", true),
        };
        let h = hash(&[
            sha.as_bytes(),
            SCRIPT.as_bytes(),
            BOX.as_bytes(),
            GATE.as_bytes(),
        ]);
        let alias = format!("recur-{kind}-{}-{}", &self.mine()[..8], &h[..16]);
        match self.image_owner(&alias).await {
            Ok(_) => return Ok(alias),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.ensure_shared().await?;
        let build = format!("recur-{}-build-{kind}", self.mine());
        self.unmake(&["delete", "-f", &build]).await?;
        let (tag, out) = (format!("{MANAGER}={}", self.manager), self.out());
        let mut launch = vec!["launch", BASE, &build, "-q", "--network", &out];
        launch.extend(["-c", &tag]);
        if vm {
            launch.extend(["--vm", "-c", "security.secureboot=false"]);
            launch.extend(["-c", "limits.cpu=2", "-c", "limits.memory=2GiB"]);
        }
        let built = async {
            self.incus(&launch, Duration::from_secs(900)).await?;
            if let Some(a) = artifact {
                let file = a.file().await.map_err(Error::transient)?;
                let len = std::fs::metadata(&file).map_err(Error::transient)?.len();
                let to = Place {
                    path: "/tmp/host.tar.gz",
                    mode: 0o600,
                    len,
                };
                self.place(&build, &to, Then::File(&file), true).await?;
            }
            let script = format!(
                "{SCRIPT}\ncat > /opt/recur/box.sh <<'RECUR_END'\n{BOX}RECUR_END\ncat > /opt/recur/gate.mjs <<'RECUR_END'\n{GATE}RECUR_END\n"
            );
            let (out, code) = self
                .script(
                    &build,
                    &script,
                    Then::Bytes(b""),
                    true,
                    Duration::from_secs(1800),
                )
                .await?;
            if code != 0 {
                return Err(Error::Rejected(format!(
                    "Recur's image could not be built on {}: {}",
                    self.server.name(),
                    out.trim()
                )));
            }
            self.incus(&["stop", &build], LIMIT).await?;
            let owner = format!("{OWNER}={}", self.manager);
            let publish = [
                "publish",
                &build,
                "--alias",
                &alias,
                "--compression",
                "none",
                "-q",
            ];
            self.incus(
                &[&publish[..], &[owner.as_str()]].concat(),
                Duration::from_secs(1800),
            )
            .await
        };
        let built = built.await;
        let _ = self.unmake(&["delete", "-f", &build]).await;
        built?;
        self.forget_images(&format!("recur-{kind}-"), &alias)
            .await?;
        Ok(alias)
    }

    /// Whose an image is, by alias.
    async fn image_owner(&self, alias: &str) -> Result<String> {
        let a = self.query(&format!("/1.0/images/aliases/{alias}")).await?;
        let fp = a["target"].as_str().unwrap_or_default();
        let i = self.query(&format!("/1.0/images/{fp}")).await?;
        Ok(i["properties"][OWNER]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }

    /// Images of this Manager's: alias and fingerprint.
    async fn images(&self) -> Result<Vec<(String, String)>> {
        let all: Vec<Value> =
            serde_json::from_str(&self.incus(&["image", "list", "-f", "json"], LIMIT).await?)
                .map_err(Error::transient)?;
        let mine = all
            .iter()
            .filter(|i| i["properties"][OWNER] == *self.manager);
        Ok(mine
            .map(|i| {
                let alias = i["aliases"][0]["name"].as_str().unwrap_or_default();
                let fp = i["fingerprint"].as_str().unwrap_or_default();
                (alias.to_owned(), fp.to_owned())
            })
            .collect())
    }

    /// Removes the own images of earlier versions. A box keeps what it was made of.
    async fn forget_images(&self, prefix: &str, current: &str) -> Result<()> {
        for (alias, fp) in self.images().await? {
            if alias.starts_with(prefix) && alias != current {
                self.unmake(&["image", "delete", &fp]).await?;
            }
        }
        Ok(())
    }

    /// Everything of a box, each step one that is done when it is there already.
    async fn create_all(&self, spec: &Spec, image: &str, own: &str, n: &Names) -> Result<()> {
        let id = &*spec.name;
        let tag = format!("{MANAGER}={}", self.manager);
        let sbx = format!("{SANDBOX}={id}");
        self.ensure_shared().await?;
        // Empty until the addresses are known: nothing passes.
        self.make(&["network", "acl", "create", &n.acl, &tag, &sbx])
            .await?;
        let closed = format!("security.acls={}", n.acl);
        // No DNS, and no route: a lease without a router.
        let dnsmasq = "raw.dnsmasq=port=0\ndhcp-option=3";
        let args = [
            "network",
            "create",
            &n.net,
            "ipv4.address=auto",
            "ipv4.nat=false",
            "ipv6.address=none",
            dnsmasq,
            &closed,
            &tag,
            &sbx,
        ];
        self.make(&args).await?;
        let net = self.query(&format!("/1.0/networks/{}", n.net)).await?;
        let cidr = net["config"]["ipv4.address"].as_str().unwrap_or_default();
        let prefix = cidr
            .rsplit_once('.')
            .map(|(p, _)| p)
            .ok_or_else(|| Error::transient(format!("{} has no address yet", n.net)))?;
        let (gate_ip, box_ip) = (format!("{prefix}.2"), format!("{prefix}.3"));
        // Where the server filters bridged traffic too (br_netfilter, which Docker loads), the
        // ACL holds between the two as well: the box's proxy port of the gate, the gate's way in.
        let rules = self.query(&format!("/1.0/network-acls/{}", n.acl)).await?;
        if rules["ingress"].as_array().is_none_or(Vec::is_empty) {
            for way in ["egress", "ingress"] {
                for (from, to, port) in [(&box_ip, &gate_ip, 3128), (&gate_ip, &box_ip, 7391)] {
                    let (from, to) = (format!("source={from}"), format!("destination={to}"));
                    let port = format!("destination_port={port}");
                    let args = ["network", "acl", "rule", "add", &n.acl, way, "action=allow"];
                    let rule = [&args[..], &["protocol=tcp", &from, &to, &port]].concat();
                    self.incus(&rule, LIMIT).await?;
                }
            }
        }
        let proxy = format!("http://{gate_ip}:3128");

        let args = [
            "init",
            own,
            &n.gate,
            "-q",
            "--network",
            &self.out(),
            "-d",
            "eth0,security.port_isolation=true",
            "-c",
            &tag,
            "-c",
            "limits.cpu=1",
            "-c",
            "limits.memory=256MiB",
            "-c",
            "limits.processes=256",
        ];
        self.make(&args).await?;
        let inside = format!("network={}", n.net);
        let at = format!("ipv4.address={gate_ip}");
        let args = [
            "config",
            "device",
            "add",
            &n.gate,
            "eth1",
            "nic",
            &inside,
            "name=eth1",
            &at,
        ];
        match self.incus(&args, LIMIT).await {
            Err(Error::Rejected(m)) if m.contains("already exists") => {}
            done => {
                done?;
            }
        }
        let mut args: Vec<String> = ["init", image, &n.bx, "-q", "--network", &n.net]
            .map(str::to_owned)
            .into();
        let mut set = |k: &str, v: &str| args.extend(["-c".into(), format!("{k}={v}")]);
        set(MANAGER, &self.manager);
        set(SANDBOX, id);
        set("limits.cpu", &spec.size.cpus.to_string());
        set("limits.memory", &format!("{}MiB", spec.size.memory_mb));
        set("environment.NODE_USE_ENV_PROXY", "1");
        set("environment.DISABLE_AUTOUPDATER", "1");
        for k in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            set(&format!("environment.{k}"), &proxy);
        }
        for k in ["NO_PROXY", "no_proxy"] {
            set(&format!("environment.{k}"), "localhost,127.0.0.1,::1");
        }
        for (k, v) in &spec.env {
            set(&format!("environment.{k}"), v);
        }
        for (k, v) in &spec.labels {
            set(&format!("{USER}{k}"), v);
        }
        match spec.vm {
            true => set("security.secureboot", "false"),
            false => set("limits.processes", "4096"),
        }
        if spec.vm {
            args.push("--vm".into());
        }
        for d in [
            format!("ipv4.address={box_ip}"),
            "security.ipv4_filtering=true".into(),
            "security.mac_filtering=true".into(),
        ] {
            args.extend(["-d".into(), format!("eth0,{d}")]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // Last: a box that is there has everything else.
        self.make(&args).await
    }

    /// Starts what was made, and has what Recur needs in it run: every step may be done already.
    async fn bring_up(&self, id: &str, n: &Names, run: Duration) -> Result<()> {
        self.start_instances(n).await?;
        let bx = self.instance(&n.bx).await?;
        let box_ip = bx["devices"]["eth0"]["ipv4.address"]
            .as_str()
            .unwrap_or_default();
        let vars = shell::vars(&[("box", box_ip)]).unwrap_or_default();
        self.must(&n.gate, &format!("{vars}{GATE_UP}"), b"").await?;
        self.must(&n.bx, BOX_UP, include_bytes!("../image/box.sh"))
            .await?;
        self.until(id, SystemTime::now() + run, true)
            .await
            .map(drop)
    }

    async fn must(&self, name: &str, script: &str, input: &[u8]) -> Result<()> {
        let (out, code) = self
            .script(name, script, Then::Bytes(input), true, LIMIT)
            .await?;
        match code {
            0 => Ok(()),
            _ => Err(Error::Rejected(out.trim().to_owned())),
        }
    }

    async fn start(&self, id: &str, n: &Names, run: Duration) -> Result<()> {
        self.start_instances(n).await?;
        self.until(id, SystemTime::now() + run, true)
            .await
            .map(drop)
    }

    async fn start_instances(&self, n: &Names) -> Result<()> {
        let gate = self.instance(&n.gate).await?;
        let published = gate["status"] == "Running" && gate["devices"]["port"].is_object();
        // Published only while it runs, on a port that is free then.
        if !published {
            self.unmake(&["config", "device", "remove", &n.gate, "port"])
                .await?;
        }
        for name in [&n.bx, &n.gate] {
            match self.incus(&["start", name], LIMIT).await {
                Err(Error::Rejected(m)) if m.contains("already running") => {}
                done => {
                    done?;
                }
            }
        }
        if published {
            return Ok(());
        }
        let from = u16::from_str_radix(&hash(&[n.gate.as_bytes()])[..4], 16);
        let from = PORTS.start + from.unwrap_or_default() % (PORTS.end - PORTS.start);
        let mut port = from;
        loop {
            let listen = format!("listen=tcp:127.0.0.1:{port}");
            let args = [
                "config",
                "device",
                "add",
                &n.gate,
                "port",
                "proxy",
                &listen,
                "connect=tcp:127.0.0.1:7000",
            ];
            match self.incus(&args, LIMIT).await {
                Err(Error::Rejected(m)) if m.contains("already in use") && port < from + 20 => {
                    port += 1;
                }
                done => return done.map(drop),
            };
        }
    }

    /// Moves the end of a running box to `at`, or only later.
    async fn until(&self, id: &str, at: SystemTime, earlier: bool) -> Result<SystemTime> {
        let n = self.names(id)?;
        let at = at
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let floor = match earlier {
            true => "0",
            false => "$(cat /run/recur/until)",
        };
        let script = format!(
            "umask 022; i=0; while [ ! -s /run/recur/until ] && [ $i -lt 100 ]; do i=$((i+1)); sleep 0.1; done; \
             t={at}; [ $t -lt {floor} ] && t={floor}; echo $t > /run/recur/until.new && \
             mv /run/recur/until.new /run/recur/until && echo $t"
        );
        let (out, code) = self
            .script(&n.bx, &script, Then::Bytes(b""), true, LIMIT)
            .await?;
        match (code, time(&out)) {
            (0, Some(t)) => Ok(t),
            _ => Err(Error::transient(format!(
                "couldn't read the sandbox's end time: {}",
                out.trim()
            ))),
        }
    }

    async fn rule(&self, n: &Names, network: &Network) -> Result<()> {
        let list = match &network.access {
            Access::Closed => Vec::new(),
            Access::Only(d) => d.clone(),
            Access::Open => vec!["*".to_owned()],
        };
        let text = serde_json::json!(list).to_string();
        let script = "umask 022; cat > /gate/rule.new && mv /gate/rule.new /gate/rule";
        let then = Then::Bytes(text.as_bytes());
        let (out, code) = self.script(&n.gate, script, then, true, LIMIT).await?;
        match code {
            0 => Ok(()),
            _ => Err(Error::transient(out.trim())),
        }
    }

    fn sandbox(&self, id: &str, i: &Value) -> Sandbox {
        let state = match i["status"].as_str().unwrap_or_default() {
            "Running" | "Ready" => State::Running,
            "Starting" | "Thawed" => State::Starting,
            "Stopping" | "Freezing" | "Aborting" => State::Stopping,
            _ => State::Asleep,
        };
        let config = i["config"].as_object().into_iter().flatten();
        let labels = config
            .filter_map(|(k, v)| Some((k.strip_prefix(USER)?.to_owned(), v.as_str()?.to_owned())));
        Sandbox {
            id: id.to_owned(),
            state,
            expires: None,
            labels: labels.collect(),
        }
    }

    /// Runs `script` in an instance with `then` as its standard input; its output is both streams.
    async fn script(
        &self,
        name: &str,
        script: &str,
        then: Then<'_>,
        root: bool,
        limit: Duration,
    ) -> Result<(String, i32)> {
        let script = shell::whole(&format!("{{ {script}\n}} 2>&1"));
        let command = shell::run_stdin(script.len());
        let mut args = vec!["exec", "-T", name];
        if !root {
            args.extend(["--user", "1000", "--group", "1000", "--cwd", "/home/recur"]);
            args.extend(["--env", "HOME=/home/recur", "--env", "USER=recur"]);
        }
        args.extend(["--", "/bin/sh", "-c", &command]);
        let stdin = Stdin {
            head: script.as_bytes(),
            then,
        };
        let ran = self.server.incus(&args, Some(stdin), limit).await?;
        // The script has no standard error: that is Incus's own, which did not run it.
        if ran.code != 0 && ran.out.is_empty() && !ran.err.trim().is_empty() {
            return Err(sort(&ran.err, &self.server.name()));
        }
        Ok((ran.out, ran.code))
    }

    async fn place(&self, name: &str, to: &Place<'_>, then: Then<'_>, root: bool) -> Result<()> {
        let (script, clean) = to.scripts()?;
        let (out, code) = self.script(name, &script, then, root, LIMIT * 5).await?;
        if code == 0 {
            return Ok(());
        }
        let _ = self
            .script(name, &clean, Then::Bytes(b""), root, LIMIT)
            .await;
        Err(match sort(&out, &self.server.name()) {
            // A short copy with nothing said: the connection ended.
            Error::Rejected(m) if m.is_empty() => Error::transient("the copy was cut off"),
            e => e,
        })
    }

    /// Everything of this Manager's on the server: boxes (only with `boxes`), gates, networks,
    /// ACLs and images. Incus itself stays. Returns what was removed.
    pub async fn remove_all(&self, boxes: bool) -> Result<Vec<String>> {
        let filter = format!("{MANAGER}={}", self.manager);
        let all: Vec<Value> =
            serde_json::from_str(&self.incus(&["list", "-f", "json", &filter], LIMIT).await?)
                .map_err(Error::transient)?;
        let sandboxes = all
            .iter()
            .filter(|i| i["config"][SANDBOX].is_string())
            .count();
        if sandboxes > 0 && !boxes {
            return Err(Error::Rejected(format!(
                "{sandboxes} sandboxes are there. Removing deletes them and whatever is on their disks."
            )));
        }
        let mut gone = Vec::new();
        for i in &all {
            let name = i["name"].as_str().unwrap_or_default();
            self.unmake(&["delete", "-f", name]).await?;
            gone.push(format!("instance {name}"));
        }
        let mine = |v: &Value| v["config"][MANAGER] == *self.manager;
        let list = |what: &'static [&'static str]| async move {
            let out = self
                .incus(&[what, &["-f", "json"][..]].concat(), LIMIT)
                .await?;
            let all: Vec<Value> = serde_json::from_str(&out).map_err(Error::transient)?;
            Ok::<_, Error>(all)
        };
        // Sandbox bridges first: the shared one is not in use then.
        let mut nets: Vec<Value> = list(&["network", "list"]).await?;
        nets.retain(mine);
        nets.sort_by_key(|n| n["config"][SANDBOX].is_null());
        for n in nets {
            let name = n["name"].as_str().unwrap_or_default();
            self.unmake(&["network", "delete", name]).await?;
            gone.push(format!("network {name}"));
        }
        for a in list(&["network", "acl", "list"]).await? {
            if mine(&a) {
                let name = a["name"].as_str().unwrap_or_default();
                self.unmake(&["network", "acl", "delete", name]).await?;
                gone.push(format!("network ACL {name}"));
            }
        }
        for (alias, fp) in self.images().await? {
            self.unmake(&["image", "delete", &fp]).await?;
            gone.push(format!(
                "image {}",
                if alias.is_empty() { &fp } else { &alias }
            ));
        }
        Ok(gone)
    }
}

struct Names {
    bx: String,
    gate: String,
    net: String,
    acl: String,
}

pub(crate) struct Place<'a> {
    pub path: &'a str,
    pub mode: u32,
    pub len: u64,
}

impl Place<'_> {
    /// What writes the file from standard input, whole or not at all, and what clears up after.
    pub(crate) fn scripts(&self) -> Result<(String, String)> {
        let vars = shell::vars(&[
            ("path", self.path),
            ("mode", &format!("{:o}", self.mode)),
            ("len", &self.len.to_string()),
        ])
        .ok_or_else(|| Error::Rejected("a path contains a NUL byte".into()))?;
        let script = format!(
            "{vars}umask 077; cd \"$HOME\" && mkdir -p -- \"$(dirname -- \"$path\")\" && cat > \"$path.new\" && \
             [ \"$(wc -c < \"$path.new\")\" -eq \"$len\" ] && chmod \"$mode\" \"$path.new\" && mv -f -- \"$path.new\" \"$path\""
        );
        Ok((
            script,
            format!("{vars}cd \"$HOME\"; rm -f -- \"$path.new\""),
        ))
    }
}

const BOX_UP: &str = include_str!("incus/box-up.sh");

const GATE_UP: &str = include_str!("incus/gate-up.sh");

/// What Incus said at `at`, as an error of the trait. What a person can do about it follows
/// Incus's words after an empty line.
fn sort(said: &str, at: &str) -> Error {
    let said = said.trim();
    let has = |words: &[&str]| words.iter().any(|w| said.contains(w));
    if has(&["o space left"]) {
        Error::quota(format!(
            "{said}\n\n{at} is out of disk space for Incus. Free up space in its storage pool there, then try again."
        ))
    } else if has(&[
        "needed permissions to talk to the incus daemon",
        "permission denied",
    ]) {
        Error::Auth(format!(
            "{said}\n\nThe ssh user may not use Incus on {at}: it is not in the group incus-admin, which gives that. Add it there with `sudo usermod -aG incus-admin $USER`, sign in anew (an ssh connection your config keeps open has the old groups: `ssh -O exit {at}`), then Check again."
        ))
    } else if has(&["apparmor", "AppArmor", "cgroup"]) && has(&["start", "Start", "run"]) {
        Error::Rejected(format!(
            "{said}\n\nIncus on {at} cannot start containers, as happens when the server is itself a container without nesting. On its host, allow it with `incus config set <its name> security.nesting=true` and restart it."
        ))
    } else if has(&[
        "is not running",
        "connection reset",
        "connection refused",
        "Failed to connect",
        "broken pipe",
        "EOF",
        "deadline exceeded",
        "is busy",
        "in use by another",
    ]) {
        Error::transient(said)
    } else if has(&["not found", "Not Found", "doesn't exist"]) {
        Error::NotFound(said.to_owned())
    } else {
        Error::Rejected(said.to_owned())
    }
}

#[async_trait]
impl Driver for Incus {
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
        let info = self.query("/1.0").await?;
        let env = &info["environment"];
        let version = env["server_version"].as_str().unwrap_or_default();
        let major = version
            .split('.')
            .next()
            .and_then(|v| v.parse::<u32>().ok());
        if major.is_none_or(|m| m < 6) {
            return Err(Error::Rejected(format!(
                "Incus {version} runs on {}.\n\nRecur needs 6.0 or newer, which Debian 13 and Ubuntu 24.04 have. Update it there with `sudo apt install incus`, then Check again.",
                self.server.name()
            )));
        }
        let host = self.server.name();
        let profile = self.query("/1.0/profiles/default").await?;
        let Some(pool) = profile["devices"]["root"]["pool"].as_str() else {
            return Err(Error::Rejected(format!(
                "Incus on {host} has no storage pool.\n\nIt is installed and not set up, and every sandbox needs a pool for its disk. Set it up with Install below, or run there `incus admin init --minimal`, then Check again."
            )));
        };
        let space = self
            .query(&format!("/1.0/storage-pools/{pool}/resources"))
            .await?;
        let total = space["space"]["total"].as_u64().unwrap_or_default();
        let free = total.saturating_sub(space["space"]["used"].as_u64().unwrap_or_default());
        let no_vms = !env["driver"].as_str().unwrap_or_default().contains("qemu");
        let vms = match no_vms {
            false => "virtual machines too",
            true => "no virtual machines",
        };
        let running = self.list().await?;
        Ok(Account {
            name: format!(
                "Incus {version} on {}: {} GB free in the pool {pool}, {vms}",
                env["server_name"].as_str().unwrap_or(&host),
                free >> 30
            ),
            arch: match env["kernel_architecture"].as_str().unwrap_or_default() {
                "aarch64" | "arm64" => "arm64",
                _ => "amd64",
            },
            running: running.iter().filter(|s| s.state == State::Running).count(),
            max_running: None,
            prices: Vec::new(),
            prices_url: "",
            no_vms,
        })
    }

    async fn source(&self, artifact: &Artifact) -> Result<Source> {
        self.own_image(Some(artifact)).await.map(Source::Image)
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        let id = &*spec.name;
        let n = self.names(id)?;
        let image = match (&spec.source, &self.image) {
            (Source::Snapshot(s), _) => match self.image_owner(s).await {
                Ok(o) if o == self.manager => s.clone(),
                Ok(_) => return Err(Error::Rejected(format!("{s} belongs to another Manager"))),
                Err(Error::NotFound(m)) => return Err(Error::Gone(m)),
                Err(e) => return Err(e),
            },
            (Source::Image(i), _) if !i.is_empty() && !i.starts_with('-') => i.clone(),
            (Source::Default, Some(i)) => i.clone(),
            (Source::Default, None) => {
                return Err(Error::NotFound("the image was not built".into()));
            }
            _ => return Err(Error::Rejected("not an image".into())),
        };
        // The gate runs Recur's own, whatever the box runs; a VM cannot run a container's image.
        let own = match &self.image {
            Some(i) => i.clone(),
            None if image.starts_with("recur-box-") => image.clone(),
            None => self.newest_own().await?,
        };
        let image = match spec.vm && image.starts_with("recur-box-") {
            true => self.own_image(None).await?,
            false => image,
        };
        match self.instance(&n.bx).await {
            Ok(i) if i["status"] == "Running" => {
                // Up to its own timer, which a set-up that broke off may not have reached.
                let s = self.describe(id).await?;
                if s.expires.is_some() {
                    return Ok(s);
                }
                self.bring_up(id, &n, spec.max_run).await?;
            }
            Ok(_) => self.bring_up(id, &n, spec.max_run).await?,
            Err(Error::NotFound(_)) => {
                let made = self.create_all(spec, &image, &own, &n).await;
                // Another call of this one is at it.
                made.map_err(|e| match e {
                    Error::NotFound(m) => Error::transient(m),
                    e => e,
                })?;
                self.bring_up(id, &n, spec.max_run).await?;
            }
            Err(e) => return Err(e),
        }
        self.rule(&n, &spec.network).await?;
        self.describe(id).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        let n = self.names(id)?;
        let i = self.instance(&n.bx).await?;
        let mut s = self.sandbox(id, &i);
        if s.state == State::Running {
            let read = self
                .script(
                    &n.bx,
                    "cat /run/recur/until",
                    Then::Bytes(b""),
                    false,
                    LIMIT,
                )
                .await;
            s.expires = read.ok().and_then(|(t, _)| time(&t));
        }
        Ok(s)
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let filter = format!("{MANAGER}={}", self.manager);
        let out = self.incus(&["list", "-f", "json", &filter], LIMIT).await?;
        let all: Vec<Value> = serde_json::from_str(&out).map_err(Error::transient)?;
        Ok(all
            .iter()
            .filter_map(|i| {
                let id = i["config"][SANDBOX].as_str()?;
                let ours = self.names(id).ok()?.bx == i["name"].as_str()?;
                ours.then(|| self.sandbox(id, i))
            })
            .collect())
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        self.until(id, SystemTime::now() + by, false).await
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let n = self.names(id)?;
        self.instance(&n.bx).await?;
        for (name, how) in [(&n.bx, "--timeout=60"), (&n.gate, "--force")] {
            match self.incus(&["stop", name, how], LIMIT).await {
                Err(Error::Rejected(m)) if m.contains("already stopped") => {}
                Err(Error::NotFound(_)) if *name == n.gate => {}
                done => {
                    done?;
                }
            }
        }
        Ok(())
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let n = self.names(id)?;
        self.instance(&n.bx).await?;
        self.start(id, &n, run).await?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let n = self.names(id)?;
        for name in [&n.bx, &n.gate] {
            match self.instance(name).await {
                Ok(_) => self.unmake(&["delete", "-f", name]).await?,
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        for (kind, name, path) in [
            ("network", &n.net, "networks"),
            ("acl", &n.acl, "network-acls"),
        ] {
            let delete: &[&str] = match kind {
                "network" => &["network", "delete", name],
                _ => &["network", "acl", "delete", name],
            };
            match self.query(&format!("/1.0/{path}/{name}")).await {
                Ok(v) if v["config"][MANAGER] == *self.manager => self.unmake(delete).await?,
                Ok(_) => {
                    return Err(Error::Rejected(format!(
                        "{name} belongs to another Manager"
                    )));
                }
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let n = self.names(id)?;
        let gate = self.instance(&n.gate).await?;
        let listen = gate["devices"]["port"]["listen"].as_str();
        let port = listen
            .filter(|_| gate["status"] == "Running")
            .and_then(|l| l.strip_prefix("tcp:127.0.0.1:")?.parse().ok())
            .ok_or_else(|| Error::transient(format!("{id} has no published port")))?;
        Ok(Dial {
            address: self.server.address(port)?,
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        let n = self.names(id)?;
        self.instance(&n.gate).await?;
        self.rule(&n, network).await
    }

    async fn snapshot(&self, id: &str) -> Result<String> {
        let n = self.names(id)?;
        self.instance(&n.bx).await?;
        // Stopped, so that the copy is of one moment.
        self.sleep(id).await?;
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).map_err(Error::transient)?;
        let alias = format!("recur-snap-{}-{}", &self.mine()[..8], recur_base::hex(r));
        let owner = format!("{OWNER}={}", self.manager);
        let args = [
            "publish",
            &n.bx,
            "--alias",
            &alias,
            "--compression",
            "none",
            "-q",
            &owner,
        ];
        match self.incus(&args, Duration::from_secs(1800)).await {
            Ok(_) => Ok(alias),
            Err(e) => {
                let _ = self.delete_snapshot(&alias).await;
                Err(e)
            }
        }
    }

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        match self.image_owner(snapshot).await {
            Ok(o) if o == self.manager => self.unmake(&["image", "delete", snapshot]).await,
            Ok(_) => Err(Error::Rejected(format!(
                "{snapshot} belongs to another Manager"
            ))),
            Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let n = self.names(id)?;
        let then = Then::Bytes(b"");
        let (text, code) = self
            .script(&n.bx, exec.script, then, exec.root, exec.limit)
            .await?;
        Ok(Output::last(code, &text))
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        let n = self.names(id)?;
        for f in files {
            let to = Place {
                path: &f.path,
                mode: f.mode,
                len: f.content.len() as u64,
            };
            self.place(&n.bx, &to, Then::Bytes(&f.content), false)
                .await?;
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let n = self.names(id)?;
        let len = std::fs::metadata(from).map_err(Error::transient)?.len();
        let to = Place {
            path,
            mode: 0o600,
            len,
        };
        self.place(&n.bx, &to, Then::File(from), false).await
    }
}

impl Incus {
    /// The own container image, which gates run when a box runs another.
    async fn newest_own(&self) -> Result<String> {
        let found = self.images().await?.into_iter().map(|(a, _)| a);
        let mut own: Vec<String> = found.filter(|a| a.starts_with("recur-box-")).collect();
        own.sort();
        own.pop()
            .ok_or_else(|| Error::NotFound("Recur's image hasn't been built here yet".into()))
    }
}

#[cfg(test)]
mod tests;
