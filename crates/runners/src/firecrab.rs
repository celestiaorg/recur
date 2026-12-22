//! Sandboxes in Firecracker microVMs through Firecrab (github.com/SteelCrab/firecrab): on a Linux
//! server of the person's own over their ssh, on this Linux machine, or on this Mac in Firecrab's
//! microManager.
//!
//! Firecrab's REST API listens on 127.0.0.1:5523 there and asks nobody who they are, so it is only
//! ever called there: by `curl`, in a script that ssh (or a shell here) runs. It has no exec and no
//! file API. A VM is entered as root over ssh from there, with the per-VM key the API hands out,
//! which never leaves that machine.
//!
//! A box is a VM on a MicroNetwork of its own whose DNS has no upstream (`private_only`), with its
//! gate, a VM of Recur's image, beside it. The box's egress is `isolated`, and its security group
//! allows out only the gate's port 3128 and in only port 7391 from the bridge's own address, which
//! is where a connection to its port forward on the server's loopback comes from. The gate's group
//! allows the box in and public IPv4 out. Firecrab keeps MicroNetworks apart, a VM to its own
//! addresses, and a grouped VM from opening connections to the server. Firecrab refuses to change a
//! rule while a VM runs, so a box's rule never changes: what it may reach is the gate's
//! `/gate/rule`.
//!
//! Firecrab imports images from registries only. Recur's is built once per server and host
//! version, in a VM of `debian:13`, by mmdebstrap (`image/firecrab.sh`), and served by that VM to
//! the server's loopback through a port forward. There are no snapshots.
//!
//! Modeled on Firecrab 0.4.4.

#[cfg(test)]
mod fake;
pub mod setup;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::artifact::Artifact;
use crate::docker::{Stdin, Then, time};
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Result,
    Sandbox, Source, Spec, State, name_ok,
};
use crate::incus::{Place, Ran, hash, pipe};
use crate::shell;
use crate::ssh::{SshError, SshName};

/// What the driver is modeled on, and what Install puts there.
pub const VERSION: &str = "0.4.4";
const MANAGER: &str = "RECUR_MANAGER";
const SANDBOX: &str = "RECUR_SANDBOX";
const LABELS: &str = "RECUR_LABELS";
const LIMIT: Duration = Duration::from_secs(120);
/// What Recur's image is built in.
const BASE: &str = "debian:13";
const PORTS: std::ops::Range<u16> = 20000..60000;
/// Where a gate resolves names: its network's own resolver answers nothing outside.
const RESOLVER: &str = "1.1.1.1";
/// What a gate never reaches, as `image/gate.mjs` refuses it too.
const BLOCKED: [(u32, u8); 10] = [
    (0x0000_0000, 8),
    (0x0a00_0000, 8),
    (0x6440_0000, 10),
    (0x7f00_0000, 8),
    (0xa9fe_0000, 16),
    (0xac10_0000, 12),
    (0xc000_0000, 24),
    (0xc0a8_0000, 16),
    (0xc612_0000, 15),
    (0xe000_0000, 3),
];

/// Where Firecrab runs.
#[async_trait]
pub(crate) trait Host: Send + Sync {
    /// A request to Firecrab's API there: its status and body.
    async fn api(&self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String)>;

    /// `script` in the VM `vm` at `ip`, entered as root over ssh from there, as root or as the
    /// user `recur`, with `then` as its input. Its output is both streams.
    async fn vm(
        &self,
        vm: &str,
        ip: &str,
        script: &str,
        root: bool,
        then: Then<'_>,
        limit: Duration,
    ) -> Result<Ran>;

    /// Where a port on its loopback is dialed.
    fn address(&self, port: u16) -> Result<String>;

    /// For messages.
    fn name(&self) -> String;
}

enum How {
    Ssh(SshName),
    /// The program and arguments that run a shell command here: `/bin/sh -c`, or on a Mac
    /// microManager's `firecrab service shell -- /bin/sh -c`.
    Here(Vec<String>),
}

struct Shell(How);

impl Shell {
    async fn run(&self, script: &str, stdin: Option<Stdin<'_>>, limit: Duration) -> Result<Ran> {
        let script = shell::whole(&format!(
            "PATH=\"$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\" LC_ALL=C; export PATH LC_ALL\n{script}"
        ));
        let cmd = match &self.0 {
            How::Ssh(n) => {
                let mut c = tokio::process::Command::new("ssh");
                c.args(n.to_run(shell::run_stdin(script.len())));
                c
            }
            How::Here(argv) => {
                if argv[0].starts_with('/') && !Path::new(&argv[0]).exists() {
                    return Err(Error::Rejected(format!(
                        "{} is not there.\n\nFirecrab's CLI is not installed on this Mac. Set it up with Install below, then Check again.",
                        argv[0]
                    )));
                }
                let mut c = tokio::process::Command::new(&argv[0]);
                c.args(&argv[1..]).arg(shell::run_stdin(script.len()));
                c
            }
        };
        let ran = pipe(cmd, script.as_bytes(), stdin, limit).await?;
        if let How::Ssh(n) = &self.0
            && ran.code == 255
            && ran.out.is_empty()
        {
            let said = SshError::Connection(ran.err.trim().to_owned());
            let next = said.next_step(n, "this computer").unwrap_or_default();
            return Err(Error::transient(format!("{said}\n\n{next}")));
        }
        Ok(ran)
    }
}

/// Enters a VM: the key and the host key from the API, into files that only this script reads.
const ENTER: &str = r#"k=$(mktemp) && h=$(mktemp) || exit 125
a=http://127.0.0.1:5523/api/vms/$vm
if curl -fsS -o "$k" "$a/ssh-key" </dev/null &&
  key=$(curl -fsS "$a/ssh-host-key" </dev/null | sed -n 's/.*"publicKey" *: *"\([^"]*\)".*/\1/p') &&
  [ -n "$key" ]; then
  printf '%s %s\n' "$ip" "$key" > "$h"
  ssh -F /dev/null -i "$k" -o IdentitiesOnly=yes -o UserKnownHostsFile="$h" \
    -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=yes -o BatchMode=yes \
    -o ConnectTimeout=10 -o ServerAliveInterval=15 -o LogLevel=ERROR "root@$ip" "$inner"
  c=$?
else
  echo "Firecrab gave no key for the VM $vm" >&2
  c=125
fi
rm -f "$k" "$h"
exit $c"#;

#[async_trait]
impl Host for Shell {
    async fn api(&self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String)> {
        let url = format!("http://127.0.0.1:5523{path}");
        let vars = shell::vars(&[("method", method), ("url", &url)])
            .ok_or_else(|| Error::Rejected("not a request".into()))?;
        let data = match body {
            Some(_) => "-H 'Content-Type: application/json' --data-binary @-",
            None => "</dev/null",
        };
        let script = format!(
            "{vars}exec curl -sS -m 600 -w '\\n%{{http_code}}' -X \"$method\" {data} \"$url\""
        );
        let stdin = body.map(|b| Stdin {
            head: b.as_bytes(),
            then: Then::Bytes(b""),
        });
        let ran = self.run(&script, stdin, Duration::from_secs(620)).await?;
        let (said, code) = ran.out.rsplit_once('\n').unwrap_or(("", &ran.out));
        match (ran.code, code.trim().parse::<u16>()) {
            (0, Ok(code)) if code > 0 => Ok((code, said.to_owned())),
            (127, _) => Err(Error::Rejected(format!(
                "{}\n\nThere is no curl on {}, which Recur calls Firecrab's API with. Install it there (`sudo apt install curl`), then Check again.",
                ran.err.trim(),
                self.name()
            ))),
            _ => Err(Error::transient(format!(
                "{}\n\nFirecrab's API does not answer at 127.0.0.1:5523 on {}. Is it running? `systemctl status firecrab-api`, or on a Mac `firecrab service status`.",
                ran.err.trim(),
                self.name()
            ))),
        }
    }

    async fn vm(
        &self,
        vm: &str,
        ip: &str,
        script: &str,
        root: bool,
        then: Then<'_>,
        limit: Duration,
    ) -> Result<Ran> {
        let user = shell::quote(&format!("{{ {script}\n}} 2>&1"));
        let inside = shell::whole(&match root {
            true => format!("cd /root 2>/dev/null; exec /bin/sh -c {user}"),
            false => format!(
                "set -a; [ -r /etc/firecrab/vm.env ] && . /etc/firecrab/vm.env; set +a\n\
                 cd /home/recur && exec setpriv --reuid=1000 --regid=1000 --init-groups \
                 env HOME=/home/recur USER=recur /bin/sh -c {user}"
            ),
        });
        let inner = shell::run_stdin(inside.len());
        let vars = shell::vars(&[("vm", vm), ("ip", ip), ("inner", &inner)])
            .ok_or_else(|| Error::Rejected("not a VM".into()))?;
        let stdin = Stdin {
            head: inside.as_bytes(),
            then,
        };
        let ran = self
            .run(&format!("{vars}{ENTER}"), Some(stdin), limit)
            .await?;
        match ran.code {
            255 | 125 => Err(Error::transient(format!(
                "the VM does not answer ssh yet: {}",
                ran.err.trim()
            ))),
            _ => Ok(ran),
        }
    }

    fn address(&self, port: u16) -> Result<String> {
        match &self.0 {
            How::Ssh(n) => n.address(port).map_err(|e| Error::Rejected(e.to_string())),
            How::Here(_) => Ok(format!("ws://127.0.0.1:{port}")),
        }
    }

    fn name(&self) -> String {
        match &self.0 {
            How::Ssh(n) => n.to_string(),
            How::Here(_) => "this computer".into(),
        }
    }
}

pub struct Firecrab {
    host: Arc<dyn Host>,
    /// Whose boxes these are.
    manager: String,
    image: Option<String>,
}

struct Names {
    bx: String,
    gate: String,
    net: String,
}

/// The CLI where its installer puts it, when it is not on the PATH.
fn cli() -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("firecrab"))
        .find(|p| p.is_file());
    on_path.unwrap_or_else(|| {
        let home = std::env::var_os("HOME").unwrap_or_default();
        Path::new(&home).join(".local/bin/firecrab")
    })
}

impl Firecrab {
    /// On a server over ssh (`[user@]host[:port]` or an alias of the ssh config), or here.
    /// `manager` tags everything made there, and only what has the tag is ever touched.
    pub fn new(ssh: Option<&str>, manager: &str) -> Result<Self> {
        let how = match ssh {
            Some(s) => How::Ssh(SshName::parse(s).map_err(|e| Error::Rejected(e.to_string()))?),
            None if cfg!(target_os = "macos") => How::Here(vec![
                cli().display().to_string(),
                "service".into(),
                "shell".into(),
                "--".into(),
                "/bin/sh".into(),
                "-c".into(),
            ]),
            None => How::Here(vec!["/bin/sh".into(), "-c".into()]),
        };
        Self::with(Arc::new(Shell(how)), manager)
    }

    pub(crate) fn with(host: Arc<dyn Host>, manager: &str) -> Result<Self> {
        let plain = manager.starts_with(|c: char| c.is_ascii_alphanumeric())
            && manager
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !plain {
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
        let image = self.own_image(artifact).await?;
        self.image = Some(image.clone());
        Ok(image)
    }

    fn mine(&self) -> String {
        hash(&[self.manager.as_bytes()])[..12].to_owned()
    }

    fn names(&self, id: &str) -> Result<Names> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        let h = &hash(&[self.manager.as_bytes(), id.as_bytes()])[..12];
        Ok(Names {
            bx: format!("recur-{h}"),
            gate: format!("recur-{h}-gate"),
            net: format!("recur-{h}"),
        })
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let body = body.map(|b| b.to_string());
        let (code, said) = self.host.api(method, path, body.as_deref()).await?;
        match code {
            200..=299 if said.trim().is_empty() => Ok(Value::Null),
            200..=299 => serde_json::from_str(&said).map_err(|e| {
                let head: String = said.chars().take(300).collect();
                Error::transient(format!(
                    "{method} {path} answered what is not JSON ({e}): {head}"
                ))
            }),
            _ => Err(sort(code, &said, &self.host.name())),
        }
    }

    async fn list_of(&self, what: &str) -> Result<Vec<Value>> {
        let v = self.call("GET", &format!("/api/{what}"), None).await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    /// A VM of this Manager's, by name.
    async fn vm(&self, name: &str) -> Result<Option<Value>> {
        Ok(self
            .list_of("vms")
            .await?
            .into_iter()
            .find(|v| v["name"] == *name && v["env"][MANAGER] == *self.manager))
    }

    async fn must_vm(&self, name: &str) -> Result<Value> {
        self.vm(name)
            .await?
            .ok_or_else(|| Error::NotFound(format!("no VM {name}")))
    }

    async fn named(&self, what: &str, name: &str) -> Result<Option<Value>> {
        Ok(self
            .list_of(what)
            .await?
            .into_iter()
            .find(|v| v["name"] == *name))
    }

    /// Runs `script` in a VM; its output and exit code.
    async fn script(
        &self,
        vm: &Value,
        script: &str,
        then: Then<'_>,
        root: bool,
        limit: Duration,
    ) -> Result<(String, i32)> {
        let (id, ip) = (str_of(&vm["id"]), str_of(&vm["ipv4"]));
        let ran = self.host.vm(id, ip, script, root, then, limit).await?;
        Ok((ran.out, ran.code))
    }

    /// Like [`Self::script`], until ssh answers: a VM that just started may not yet.
    async fn when_up(
        &self,
        vm: &Value,
        script: &str,
        input: &[u8],
        within: Duration,
    ) -> Result<()> {
        let end = tokio::time::Instant::now() + within;
        loop {
            match self
                .script(vm, script, Then::Bytes(input), true, LIMIT)
                .await
            {
                Ok((_, 0)) => return Ok(()),
                Ok((out, _)) => return Err(Error::Rejected(out.trim().to_owned())),
                Err(Error::Transient { .. }) if tokio::time::Instant::now() < end => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Starts a VM and waits until it runs. What failed is in Firecrab's words.
    async fn start(&self, vm: &Value) -> Result<Value> {
        let id = str_of(&vm["id"]);
        if !matches!(str_of(&vm["state"]), "running" | "starting") {
            self.call("POST", &format!("/api/vms/{id}/start"), None)
                .await?;
        }
        let end = tokio::time::Instant::now() + LIMIT;
        loop {
            let v = self.call("GET", &format!("/api/vms/{id}"), None).await?;
            match str_of(&v["state"]) {
                "running" => return Ok(v),
                "error" => {
                    // The VM is deleted after this, and its console log with it.
                    let log = self.call("GET", &format!("/api/vms/{id}/log"), None).await;
                    let log = log.ok().map(|l| str_of(&l["consoleLog"]).to_owned());
                    return Err(start_failed(&v, log.as_deref(), &self.host.name()));
                }
                _ if tokio::time::Instant::now() > end => {
                    return Err(Error::transient(format!(
                        "{} did not start in {} seconds",
                        str_of(&v["name"]),
                        LIMIT.as_secs()
                    )));
                }
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Stops a VM and waits until it has.
    async fn stop(&self, vm: &Value) -> Result<()> {
        let id = str_of(&vm["id"]);
        let end = tokio::time::Instant::now() + LIMIT;
        let mut asked = false;
        loop {
            let v = match self.call("GET", &format!("/api/vms/{id}"), None).await {
                Err(Error::NotFound(_)) => return Ok(()),
                v => v?,
            };
            match str_of(&v["state"]) {
                "created" | "stopped" | "error" => return Ok(()),
                "running" | "paused" if !asked => {
                    self.call("POST", &format!("/api/vms/{id}/stop"), None)
                        .await?;
                    asked = true;
                }
                _ if tokio::time::Instant::now() > end => {
                    return Err(Error::transient(format!(
                        "{} did not stop in {} seconds",
                        str_of(&v["name"]),
                        LIMIT.as_secs()
                    )));
                }
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Makes what is not there yet: a network, two groups, the gate, the box, their rules and,
    /// last, the box's port forward, so that a box with one has everything.
    async fn make(&self, spec: &Spec, image: &str, own: &str, n: &Names) -> Result<()> {
        let net = self.network(&n.net, true).await?;
        let net_id = str_of(&net["id"]).to_owned();
        let mut groups = Vec::new();
        for name in [&n.bx, &n.gate] {
            let g = match self.named("security-groups", name).await? {
                Some(g) => g,
                None => {
                    let body = json!({ "name": name, "microNetworkId": net_id });
                    self.call("POST", "/api/security-groups", Some(body))
                        .await?
                }
            };
            groups.push(str_of(&g["id"]).to_owned());
        }
        let tag = |more: Value| {
            let mut env = json!({ MANAGER: self.manager });
            env.as_object_mut()
                .into_iter()
                .zip(more.as_object())
                .for_each(|(e, m)| e.extend(m.clone()));
            env
        };
        let gate = self
            .ensure_vm(json!({
                "name": n.gate, "template": own, "cpu": 1, "ram": 256,
                "diskGb": self.disk(own, 4).await?, "microNetworkId": net_id,
                "securityGroupId": groups[1], "egressPolicy": "internet", "env": tag(json!({})),
            }))
            .await?;
        let proxy = format!("http://{}:3128", str_of(&gate["ipv4"]));
        let mut env = json!({
            SANDBOX: spec.name,
            "NODE_USE_ENV_PROXY": "1",
            "DISABLE_AUTOUPDATER": "1",
            "NO_PROXY": "localhost,127.0.0.1,::1",
            "no_proxy": "localhost,127.0.0.1,::1",
        });
        for k in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            env[k] = json!(proxy);
        }
        let labels: Vec<String> = spec
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        env[LABELS] = json!(labels.join(";"));
        for (k, v) in &spec.env {
            env[k] = json!(v);
        }
        let memory = spec.size.memory_mb.clamp(128, 32768).next_power_of_two();
        let bx = self
            .ensure_vm(json!({
                "name": n.bx, "template": image, "cpu": spec.size.cpus.clamp(1, 32), "ram": memory,
                "diskGb": self.disk(image, 32).await?, "microNetworkId": net_id,
                "securityGroupId": groups[0], "egressPolicy": "isolated", "env": tag(env),
            }))
            .await?;
        let (gate_ip, box_ip) = (str_of(&gate["ipv4"]), str_of(&bx["ipv4"]));
        let rule = |way: &str, from: u16, to: u16, peer: &str| json!({ "direction": way, "protocol": "tcp", "portFrom": from, "portTo": to, "peerCidr": peer });
        let box_rules = [
            rule("egress", 3128, 3128, &format!("{gate_ip}/32")),
            rule(
                "ingress",
                7391,
                7391,
                &format!("{}/32", str_of(&net["gateway"])),
            ),
        ];
        let mut gate_rules = vec![rule("ingress", 3128, 3128, &format!("{box_ip}/32"))];
        for p in public() {
            gate_rules.push(rule("egress", 1, 65535, &p));
            let mut dns = rule("egress", 53, 53, &p);
            dns["protocol"] = json!("udp");
            gate_rules.push(dns);
        }
        for (g, rules) in groups.iter().zip([json!(box_rules), json!(gate_rules)]) {
            let path = format!("/api/security-groups/{g}/rules");
            self.call("PUT", &path, Some(json!({ "rules": rules })))
                .await?;
        }
        let port = self.free_port(&n.bx).await?;
        let forward =
            json!({ "portForwards": [{ "hostPort": port, "guestPort": 7391, "protocol": "tcp" }] });
        let path = format!("/api/vms/{}/port-forwards", str_of(&bx["id"]));
        self.call("PUT", &path, Some(forward)).await.map(drop)
    }

    async fn ensure_vm(&self, body: Value) -> Result<Value> {
        match self.vm(str_of(&body["name"])).await? {
            Some(v) => Ok(v),
            None => self.call("POST", "/api/vms", Some(body)).await,
        }
    }

    /// At least `gb`, and what the image needs.
    async fn disk(&self, image: &str, gb: u64) -> Result<u64> {
        let i = self
            .call("GET", &format!("/api/images/{image}"), None)
            .await;
        let i = i.map_err(|e| match e {
            Error::NotFound(_) => {
                Error::NotFound(format!("there is no image {image} on {}", self.host.name()))
            }
            e => e,
        })?;
        Ok(i["minDiskGb"].as_u64().unwrap_or(0).max(gb))
    }

    /// A MicroNetwork of its own name. A box's has no DNS upstream; the build's has.
    async fn network(&self, name: &str, closed: bool) -> Result<Value> {
        if let Some(n) = self.named("micro-networks", name).await? {
            return Ok(n);
        }
        let h = hash(&[name.as_bytes()]);
        let start = u16::from_str_radix(&h[..4], 16).unwrap_or_default();
        let mut last = None;
        // In 10.224.0.0/11, by the name, and the next where that overlaps another.
        for i in 0..24 {
            let n = start.wrapping_add(i * 97) % 8192;
            let cidr = format!("10.{}.{}.0/24", 224 + n / 256, n % 256);
            let mut body = json!({ "name": name, "subnetCidr": cidr, "internetEnabled": true });
            if closed {
                body["dnsMode"] = json!("private_only");
            }
            match self.call("POST", "/api/micro-networks", Some(body)).await {
                Err(Error::Rejected(m)) if m.contains("overlaps") => last = Some(m),
                done => return done,
            }
        }
        Err(Error::quota(format!(
            "no free /24 in 10.224.0.0/11 on {}: {}",
            self.host.name(),
            last.unwrap_or_default()
        )))
    }

    /// A host port no VM forwards yet, by the name first.
    async fn free_port(&self, name: &str) -> Result<u16> {
        let taken: Vec<u64> = self
            .list_of("vms")
            .await?
            .iter()
            .flat_map(|v| v["portForwards"].as_array().cloned().unwrap_or_default())
            .filter_map(|f| f["hostPort"].as_u64())
            .collect();
        let from = u16::from_str_radix(&hash(&[name.as_bytes()])[..4], 16).unwrap_or_default();
        let span = PORTS.end - PORTS.start;
        (0..span)
            .map(|i| PORTS.start + (from.wrapping_add(i)) % span)
            .find(|p| !taken.contains(&u64::from(*p)))
            .ok_or_else(|| Error::quota("no free port"))
    }

    /// Starts both and has what Recur needs run in them: every step may be done already.
    async fn bring_up(&self, id: &str, n: &Names, run: Duration) -> Result<()> {
        let gate = self.start(&self.must_vm(&n.gate).await?).await?;
        let bx = self.start(&self.must_vm(&n.bx).await?).await?;
        let vars =
            shell::vars(&[("box", str_of(&bx["ipv4"])), ("dns", RESOLVER)]).unwrap_or_default();
        let up = Duration::from_secs(180);
        self.when_up(&gate, &format!("{vars}{GATE_UP}"), b"", up)
            .await?;
        self.when_up(&bx, BOX_UP, include_bytes!("../image/box.sh"), up)
            .await?;
        self.until(id, SystemTime::now() + run, true)
            .await
            .map(drop)
    }

    /// Moves the end of a running box to `at`, or only later.
    async fn until(&self, id: &str, at: SystemTime, earlier: bool) -> Result<SystemTime> {
        let bx = self.must_vm(&self.names(id)?.bx).await?;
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
            .script(&bx, &script, Then::Bytes(b""), true, LIMIT)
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
        let gate = self.must_vm(&n.gate).await?;
        let script = "umask 022; cat > /gate/rule.new && mv /gate/rule.new /gate/rule";
        let then = Then::Bytes(text.as_bytes());
        let (out, code) = self.script(&gate, script, then, true, LIMIT).await?;
        match code {
            0 => Ok(()),
            _ => Err(Error::transient(out.trim())),
        }
    }

    fn sandbox(&self, id: &str, v: &Value) -> Sandbox {
        let state = match str_of(&v["state"]) {
            "running" => State::Running,
            "starting" | "resuming" => State::Starting,
            "stopping" | "pausing" => State::Stopping,
            _ => State::Asleep,
        };
        let labels = str_of(&v["env"][LABELS])
            .split(';')
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()));
        Sandbox {
            id: id.to_owned(),
            state,
            expires: None,
            labels: labels.collect(),
        }
    }

    /// Recur's own image: the newest that has `artifact`'s host, built where it is not there.
    async fn own_image(&self, artifact: &Artifact) -> Result<String> {
        const BUILD: &str = include_str!("../image/firecrab.sh");
        const SETUP: &str = include_str!("../image/incus.sh");
        const BOX: &str = include_str!("../image/box.sh");
        const GATE: &str = include_str!("../image/gate.mjs");
        let h = hash(&[
            artifact.sha512.as_bytes(),
            BUILD.as_bytes(),
            SETUP.as_bytes(),
            BOX.as_bytes(),
            GATE.as_bytes(),
        ]);
        let tag = format!("recur-{}-{}", &self.mine()[..8], &h[..16]);
        let images = self.list_of("images").await?;
        let installed = |i: &&Value| i["installed"] == true && str_of(&i["alias"]).contains(&tag);
        if let Some(i) = images.iter().find(installed) {
            return Ok(str_of(&i["alias"]).to_owned());
        }
        let base = self.import(BASE).await?;
        let net = self
            .network(&format!("recur-{}-out", self.mine()), false)
            .await?;
        let name = format!("recur-{}-build", self.mine());
        if let Some(old) = self.vm(&name).await? {
            self.remove_vm(&old).await?;
        }
        let builder = self
            .call(
                "POST",
                "/api/vms",
                Some(json!({
                    "name": name, "template": base, "cpu": 2, "ram": 4096, "diskGb": 16,
                    "microNetworkId": net["id"], "egressPolicy": "internet",
                    "env": { MANAGER: self.manager },
                })),
            )
            .await?;
        let built = async {
            let port = self.free_port(&name).await?;
            let forward = json!({ "portForwards": [{ "hostPort": port, "guestPort": 5000, "protocol": "tcp" }] });
            let path = format!("/api/vms/{}/port-forwards", str_of(&builder["id"]));
            self.call("PUT", &path, Some(forward)).await?;
            let vm = self.start(&builder).await?;
            // Its first boot installs the ssh server from the internet.
            self.when_up(&vm, "true", b"", Duration::from_secs(900))
                .await?;
            let file = artifact.file().await.map_err(Error::transient)?;
            let len = std::fs::metadata(&file).map_err(Error::transient)?.len();
            let to = Place {
                path: "/tmp/host.tar.gz",
                mode: 0o600,
                len,
            };
            let (place, _) = to.scripts()?;
            let (out, code) = self
                .script(&vm, &place, Then::File(&file), true, LIMIT * 5)
                .await?;
            if code != 0 {
                return Err(Error::transient(format!(
                    "the host did not arrive: {}",
                    out.trim()
                )));
            }
            let setup = format!(
                "{SETUP}\ncat > /opt/recur/box.sh <<'RECUR_END'\n{BOX}RECUR_END\ncat > /opt/recur/gate.mjs <<'RECUR_END'\n{GATE}RECUR_END\n"
            );
            let (out, code) = self
                .script(
                    &vm,
                    BUILD,
                    Then::Bytes(setup.as_bytes()),
                    true,
                    Duration::from_secs(2700),
                )
                .await?;
            if code != 0 {
                let last: Vec<&str> = out.trim().lines().rev().take(25).collect();
                let last: Vec<&str> = last.into_iter().rev().collect();
                return Err(Error::Rejected(format!(
                    "Recur's image could not be built on {}: {}",
                    self.host.name(),
                    last.join("\n")
                )));
            }
            self.import(&format!("127.0.0.1:{port}/{tag}:latest")).await
        };
        let built = built.await;
        let _ = self.remove_vm(&builder).await;
        let alias = built?;
        // Earlier ones of this Manager's, where no box uses them any more.
        let mine = format!("recur-{}-", &self.mine()[..8]);
        for i in images {
            let a = str_of(&i["alias"]);
            if a.contains(&mine) && a != alias {
                let _ = self.call("DELETE", &format!("/api/images/{a}"), None).await;
            }
        }
        Ok(alias)
    }

    /// Imports an OCI image, or finds it imported, and returns its alias.
    async fn import(&self, reference: &str) -> Result<String> {
        let q = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("reference", reference)
            .finish();
        let seen = self
            .call("GET", &format!("/api/oci/inspect?{q}"), None)
            .await?;
        let alias = str_of(&seen["alias"]).to_owned();
        if alias.is_empty() {
            return Err(Error::Rejected(format!(
                "Firecrab cannot import {reference}: {seen}"
            )));
        }
        match self
            .call("GET", &format!("/api/images/{alias}"), None)
            .await
        {
            Ok(i) if i["installed"] == true => return Ok(alias),
            Ok(_) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let body = json!({ "reference": reference });
        match self.call("POST", "/api/oci/import", Some(body)).await {
            Ok(_) => {}
            Err(Error::Transient { message, .. }) if message.contains("import_in_progress") => {}
            Err(e) => return Err(e),
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(3600);
        loop {
            let job = self
                .call("GET", &format!("/api/oci/import/{alias}"), None)
                .await?;
            match str_of(&job["status"]) {
                "succeeded" => return Ok(alias),
                "failed" => {
                    let log = str_of(&job["log"])
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or_default();
                    return Err(Error::Rejected(format!(
                        "Firecrab could not import {reference}: {log}"
                    )));
                }
                _ if tokio::time::Instant::now() > end => {
                    return Err(Error::transient(format!(
                        "importing {reference} took an hour"
                    )));
                }
                _ => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }

    async fn remove_vm(&self, vm: &Value) -> Result<()> {
        self.stop(vm).await?;
        match self
            .call("DELETE", &format!("/api/vms/{}", str_of(&vm["id"])), None)
            .await
        {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(drop),
        }
    }

    /// Recur's own image, which gates run when a box runs another.
    async fn newest_own(&self) -> Result<String> {
        let mine = format!("recur-{}-", &self.mine()[..8]);
        let images = self.list_of("images").await?;
        let own = images
            .iter()
            .filter(|i| i["installed"] == true && str_of(&i["alias"]).contains(&mine));
        own.map(|i| str_of(&i["alias"]).to_owned())
            .max()
            .ok_or_else(|| Error::NotFound("Recur's image hasn't been built here yet".into()))
    }
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// Public IPv4 as CIDRs: everything but [`BLOCKED`].
fn public() -> Vec<String> {
    fn split(net: u32, len: u8, out: &mut Vec<String>) {
        let mask = |l: u8| u32::MAX.checked_shl(32 - u32::from(l)).unwrap_or(0);
        let inside = |(b, l): &(u32, u8)| *l <= len && net & mask(*l) == *b;
        let overlaps = |(b, l): &(u32, u8)| *l > len && b & mask(len) == net;
        if BLOCKED.iter().any(overlaps) {
            split(net, len + 1, out);
            split(net | 1 << (31 - len), len + 1, out);
        } else if !BLOCKED.iter().any(inside) {
            out.push(format!("{}/{len}", std::net::Ipv4Addr::from(net)));
        }
    }
    let mut out = Vec::new();
    split(0, 0, &mut out);
    out
}

/// Why a VM did not start, in Firecrab's words, and what to do.
fn start_failed(v: &Value, log: Option<&str>, at: &str) -> Error {
    let steps = v["startupTimeline"].as_array().cloned().unwrap_or_default();
    let failed = steps.iter().rev().find(|s| s["outcome"] == "failed");
    let said = failed.map_or("it stopped with an error".to_owned(), |s| {
        format!("{}: {}", str_of(&s["step"]), str_of(&s["detail"]))
    });
    let name = str_of(&v["name"]);
    let next = if said.contains("shim exited") || said.to_lowercase().contains("kvm") {
        format!(
            "Firecracker could not start a VM on {at}. It needs /dev/kvm there, usable by Firecrab's user: check with `ls -l /dev/kvm` and `firecrab doctor`. On a VM, turn on nested virtualization."
        )
    } else if said.contains("dnsmasq") {
        format!(
            "Firecrab's DNS for its networks did not start on {at}. Another DNS server may hold port 53 there, as the dnsmasq service that its installer brings does: `sudo systemctl disable --now dnsmasq`, then `sudo systemctl restart firecrab-helper`."
        )
    } else if said.contains("network readiness") {
        format!(
            "Its network on {at} may drop what VMs send to their own host. In Settings > Sandboxes, Check {at} again: it shows the fix if that one is missing."
        )
    } else if let Some(log) = log.filter(|l| !l.trim().is_empty()) {
        let lines: Vec<&str> = log
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
            .collect();
        format!(
            "The end of its console log:\n{}",
            lines[lines.len().saturating_sub(20)..].join("\n")
        )
    } else {
        format!(
            "See its console log: `curl -s http://127.0.0.1:5523/api/vms/{}/log` on {at}.",
            str_of(&v["id"])
        )
    };
    Error::Rejected(format!("{name} did not start: {said}\n\n{next}"))
}

/// What the API answered, as an error of the trait.
fn sort(code: u16, said: &str, at: &str) -> Error {
    let v: Value = serde_json::from_str(said).unwrap_or_default();
    let e = &v["error"];
    let mut message = e["message"].as_str().unwrap_or(said.trim()).to_owned();
    if let Some(f) = e["fields"].as_object().filter(|f| !f.is_empty()) {
        let fields: Vec<String> = f
            .iter()
            .map(|(k, v)| format!("{k} {}", str_of(v)))
            .collect();
        message = format!("{message}: {}", fields.join(", "));
    }
    let what = e["code"].as_str().unwrap_or_default();
    if !what.is_empty() {
        message = format!("{message} ({what})");
    }
    match code {
        404 => Error::NotFound(message),
        429 => Error::quota(format!(
            "{message}\n\nDocker Hub refuses more anonymous pulls for now, from {at}. Try again later, or save a Docker Hub login in Firecrab's dashboard (Pipe Registry)."
        )),
        409 if what.ends_with("in_progress") => Error::transient(message),
        500..=599 => Error::transient(message),
        _ if message.contains("o space left") => Error::quota(format!(
            "{message}\n\n{at} is out of disk space for Firecrab. Free up space there, then try again."
        )),
        _ => Error::Rejected(message),
    }
}

const BOX_UP: &str = include_str!("firecrab/box-up.sh");

const GATE_UP: &str = include_str!("firecrab/gate-up.sh");

#[async_trait]
impl Driver for Firecrab {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keeps_memory: false,
            keeps_disk: true,
            max_run: None,
            can_extend: true,
            stops_itself: true,
            limits_network: true,
            wakes_on_dial: false,
            snapshots: false,
            stops_when_done: true,
        }
    }

    async fn check(&self) -> Result<Account> {
        let info = self.call("GET", "/api/info", None).await?;
        let at = self.host.name();
        let version = str_of(&info["version"]);
        let parts: Vec<u32> = version.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        if parts < vec![0, 4, 4] {
            return Err(Error::Rejected(format!(
                "Firecrab {version} runs on {at}.\n\nRecur needs {VERSION} or newer. Update it there with `firecrab update --apply`, then Check again."
            )));
        }
        for (key, what) in [
            ("apiService", "firecrab-api"),
            ("netHelperService", "firecrab-helper"),
        ] {
            let state = str_of(&info[key]);
            if !matches!(state, "active" | "unknown") {
                return Err(Error::Rejected(format!(
                    "{what} is {state} on {at}.\n\nIt makes Firecrab's networks. Start it there with `sudo systemctl start {what}`, and see `firecrab doctor` for why it stopped, then Check again."
                )));
            }
        }
        let Some(fc) = info["firecrackerVersion"].as_str() else {
            return Err(Error::Rejected(format!(
                "Firecrab on {at} finds no Firecracker.\n\nInstall it again there (Install below), or see `firecrab doctor`, then Check again."
            )));
        };
        let host = self.call("GET", "/api/host", None).await?;
        let p = &host["platform"];
        let running = self.list().await?;
        Ok(Account {
            name: format!(
                "Firecrab {version} (Firecracker {}) on {}: {} GB free",
                fc.trim_start_matches('v'),
                match str_of(&p["system"]) {
                    "" => at.clone(),
                    s => format!("{at}, {s}"),
                },
                host["diskAvailableGib"].as_u64().unwrap_or(0)
            ),
            arch: match str_of(&p["architecture"]) {
                "arm64" | "aarch64" => "arm64",
                _ => "amd64",
            },
            running: running.iter().filter(|s| s.state == State::Running).count(),
            max_running: None,
            prices: Vec::new(),
            no_vms: false,
            prices_url: "",
        })
    }

    async fn source(&self, artifact: &Artifact) -> Result<Source> {
        self.own_image(artifact).await.map(Source::Image)
    }

    async fn create(&self, spec: &Spec) -> Result<Sandbox> {
        spec.check()?;
        let id = &*spec.name;
        let n = self.names(id)?;
        let image = match (&spec.source, &self.image) {
            (Source::Snapshot(_), _) => {
                return Err(Error::Rejected("Firecrab has no snapshots".into()));
            }
            (Source::Image(i), _) if !i.is_empty() && !i.contains(['/', '?', '#']) => i.clone(),
            (Source::Default, Some(i)) => i.clone(),
            (Source::Default, None) => {
                return Err(Error::NotFound("the image was not built".into()));
            }
            _ => return Err(Error::Rejected("not an image".into())),
        };
        let own = match &self.image {
            Some(i) => i.clone(),
            None if image.contains(&format!("recur-{}-", &self.mine()[..8])) => image.clone(),
            None => self.newest_own().await?,
        };
        match self.vm(&n.bx).await? {
            Some(v) if v["portForwards"].as_array().is_some_and(|f| !f.is_empty()) => {
                let s = self.describe(id).await?;
                // Up to its own timer, which a set-up that broke off may not have reached.
                if s.expires.is_none() {
                    self.bring_up(id, &n, spec.max_run).await?;
                }
            }
            _ => {
                self.make(spec, &image, &own, &n).await?;
                self.bring_up(id, &n, spec.max_run).await?;
            }
        }
        self.rule(&n, &spec.network).await?;
        self.describe(id).await
    }

    async fn describe(&self, id: &str) -> Result<Sandbox> {
        let v = self.must_vm(&self.names(id)?.bx).await?;
        let mut s = self.sandbox(id, &v);
        if s.state == State::Running {
            let read = self
                .script(&v, "cat /run/recur/until", Then::Bytes(b""), true, LIMIT)
                .await;
            s.expires = read.ok().and_then(|(t, _)| time(&t));
        }
        Ok(s)
    }

    async fn list(&self) -> Result<Vec<Sandbox>> {
        let vms = self.list_of("vms").await?;
        Ok(vms
            .iter()
            .filter(|v| v["env"][MANAGER] == *self.manager)
            .filter_map(|v| {
                let id = v["env"][SANDBOX].as_str()?;
                let ours = self.names(id).ok()?.bx == str_of(&v["name"]);
                ours.then(|| self.sandbox(id, v))
            })
            .collect())
    }

    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime> {
        self.until(id, SystemTime::now() + by, false).await
    }

    async fn sleep(&self, id: &str) -> Result<()> {
        let n = self.names(id)?;
        self.stop(&self.must_vm(&n.bx).await?).await?;
        match self.vm(&n.gate).await? {
            Some(g) => self.stop(&g).await,
            None => Ok(()),
        }
    }

    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox> {
        let n = self.names(id)?;
        self.must_vm(&n.bx).await?;
        self.bring_up(id, &n, run).await?;
        self.describe(id).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let n = self.names(id)?;
        for name in [&n.bx, &n.gate] {
            if let Some(v) = self.vm(name).await? {
                self.remove_vm(&v).await?;
            }
        }
        for (what, name) in [
            ("security-groups", &n.bx),
            ("security-groups", &n.gate),
            ("micro-networks", &n.net),
        ] {
            if let Some(v) = self.named(what, name).await? {
                match self
                    .call("DELETE", &format!("/api/{what}/{}", str_of(&v["id"])), None)
                    .await
                {
                    Err(Error::NotFound(_)) => {}
                    done => {
                        done?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let v = self.must_vm(&self.names(id)?.bx).await?;
        let port = v["portForwards"][0]["hostPort"]
            .as_u64()
            .filter(|_| v["state"] == "running")
            .ok_or_else(|| Error::transient(format!("{id} has no published port")))?;
        Ok(Dial {
            address: self.host.address(port as u16)?,
            headers: Vec::new(),
        })
    }

    async fn set_network(&self, id: &str, network: &Network) -> Result<()> {
        network.check()?;
        self.rule(&self.names(id)?, network).await
    }

    async fn snapshot(&self, _id: &str) -> Result<String> {
        Err(Error::Rejected(
            "Firecrab has no snapshots: it cannot make an image of a VM's disk".into(),
        ))
    }

    async fn delete_snapshot(&self, _snapshot: &str) -> Result<()> {
        Ok(())
    }

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output> {
        let v = self.must_vm(&self.names(id)?.bx).await?;
        let then = Then::Bytes(b"");
        let (text, code) = self
            .script(&v, exec.script, then, exec.root, exec.limit)
            .await?;
        Ok(Output::last(code, &text))
    }

    async fn put(&self, id: &str, files: &[File]) -> Result<()> {
        let v = self.must_vm(&self.names(id)?.bx).await?;
        for f in files {
            let to = Place {
                path: &f.path,
                mode: f.mode,
                len: f.content.len() as u64,
            };
            self.place(&v, &to, Then::Bytes(&f.content)).await?;
        }
        Ok(())
    }

    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()> {
        let v = self.must_vm(&self.names(id)?.bx).await?;
        let len = std::fs::metadata(from).map_err(Error::transient)?.len();
        let to = Place {
            path,
            mode: 0o600,
            len,
        };
        self.place(&v, &to, Then::File(from)).await
    }
}

impl Firecrab {
    async fn place(&self, vm: &Value, to: &Place<'_>, then: Then<'_>) -> Result<()> {
        let (script, clean) = to.scripts()?;
        let (out, code) = self.script(vm, &script, then, false, LIMIT * 5).await?;
        if code == 0 {
            return Ok(());
        }
        let _ = self
            .script(vm, &clean, Then::Bytes(b""), false, LIMIT)
            .await;
        Err(match out.trim() {
            // A short copy with nothing said: the connection ended.
            "" => Error::transient("the copy was cut off"),
            said => Error::Rejected(said.to_owned()),
        })
    }
}

#[cfg(test)]
mod tests;
