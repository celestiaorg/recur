//! Sandboxes in Docker, through the `docker` CLI: the local engine, one reached over ssh, or a
//! context's.
//!
//! A box is a container on an internal network of its own, with its home in a volume. Nothing is
//! published from it and it has no way out: a second small container, its gate, is on that network
//! and on one outside, relays the one published port (loopback only) to the host and lets requests
//! to allowed domains out (`image/gate.mjs`). The box stops itself at its time (`image/box.sh`).
//!
//! What Docker cannot do here: limit a volume's size, or allow what does not
//! use `HTTPS_PROXY` (ssh, plain HTTP, UDP). Names resolve at the gate only. A domain is checked as
//! the client asks for it, and what it then says inside TLS is not.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::artifact::Artifact;
use crate::driver::{
    Access, Account, Capabilities, Dial, Driver, Error, Exec, File, Network, Output, Result,
    Sandbox, Source, Spec, State, name_ok,
};
use crate::shell;
use crate::ssh::{SshError, SshName};

const MANAGER: &str = "build.recur.manager";
const SANDBOX: &str = "build.recur.sandbox";
const USER: &str = "build.recur.label.";
/// Of a snapshot, which is a volume: what its boxes run.
const IMAGE: &str = "build.recur.image";
const LIMIT: Duration = Duration::from_secs(120);
/// The end of a command's output that is kept: whole JSON lists of a busy server fit in it.
const MAX_OUT: usize = 16 << 20;
/// What is put into a command's environment besides.
const PROXY: &str = "http://gate:3128";
/// A little more than the box needs to end its host.
const STOP_SECONDS: &str = "40";

pub struct Docker {
    engine: Engine,
    /// Whose boxes these are.
    manager: String,
    image: Option<String>,
}

enum Engine {
    Here,
    Context(String),
    /// Its name, and its `ssh://` URL.
    Ssh(SshName, String),
}

/// What a person calls the machine the driver runs on.
const HERE: &str = if cfg!(target_os = "macos") {
    "this Mac"
} else {
    "this computer"
};

fn plain(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl Docker {
    /// `manager` tags everything made here, and only what has the tag is ever touched: its machine
    /// id will do. `context` is a Docker context's name.
    pub fn new(context: Option<&str>, manager: &str) -> Result<Self> {
        if !context.is_none_or(plain) {
            return Err(Error::Rejected("not a Docker context name".into()));
        }
        Self::with(
            context.map_or(Engine::Here, |c| Engine::Context(c.to_owned())),
            manager,
        )
    }

    /// The engine of a machine reached by the system `ssh` (`[user@]host[:port]` or a name of the
    /// ssh config), as `docker --host ssh://…`: nothing is added to the Docker config.
    pub fn over_ssh(ssh: &str, manager: &str) -> Result<Self> {
        let name = SshName::parse(ssh).map_err(|e| Error::Rejected(e.to_string()))?;
        let url = name.url().map_err(|e| Error::Rejected(e.to_string()))?;
        Self::with(Engine::Ssh(name, url), manager)
    }

    fn with(engine: Engine, manager: &str) -> Result<Self> {
        if !plain(manager) {
            return Err(Error::Rejected("not a valid Manager ID".into()));
        }
        Ok(Self {
            engine,
            manager: manager.to_ascii_lowercase(),
            image: None,
        })
    }

    /// What a person calls the machine whose engine this is.
    fn at(&self) -> &str {
        match &self.engine {
            Engine::Here => HERE,
            Engine::Context(c) => c,
            Engine::Ssh(n, _) => n.host(),
        }
    }

    fn sort(&self, said: &str) -> Error {
        sort(said, self.at())
    }

    /// Builds the image with `artifact`'s host where there is none yet, and makes it the default.
    pub async fn build(&mut self, artifact: &Artifact) -> Result<String> {
        let image = self.image_of(artifact).await?;
        self.image = Some(image.clone());
        Ok(image)
    }

    async fn image_of(&self, artifact: &Artifact) -> Result<String> {
        let image = format!("recur-box:{}", image_tag(artifact));
        match self.inspect("image", &image).await {
            Ok(_) => {}
            Err(Error::NotFound(_)) => {
                let dir = image_context(artifact).await?;
                let dir = dir.path().display().to_string();
                let label = format!("{MANAGER}={}", self.manager);
                let args = ["build", "-q", "--label", &label, "-t", &image, &dir];
                self.run(&args, None, Duration::from_secs(1800)).await?;
                self.forget_images(&label, &image).await?;
            }
            Err(e) => return Err(e),
        }
        Ok(image)
    }

    /// Removes the images of earlier versions. Those a box still has are refused, and stay.
    async fn forget_images(&self, label: &str, current: &str) -> Result<()> {
        let filter = format!("label={label}");
        let format = "{{.Repository}}:{{.Tag}}";
        let args = [
            "image",
            "ls",
            "--filter",
            &filter,
            "--format",
            format,
            "recur-box",
        ];
        for old in self.run(&args, None, LIMIT).await?.lines() {
            if old != current {
                let _ = self.run(&["image", "rm", old], None, LIMIT).await;
            }
        }
        Ok(())
    }

    /// The newest of Recur's own images here, which gates run: a box's may be anybody's.
    async fn own_image(&self) -> Result<String> {
        let filter = format!("label={MANAGER}={}", self.manager);
        let format = "{{.Repository}}:{{.Tag}}";
        let args = [
            "image",
            "ls",
            "--filter",
            &filter,
            "--format",
            format,
            "recur-box",
        ];
        let all = self.run(&args, None, LIMIT).await?;
        let own = |i: &&str| {
            let tag = i.strip_prefix("recur-box:").unwrap_or_default();
            tag.len() == 16 && tag.bytes().all(|b| b.is_ascii_hexdigit())
        };
        let found = all.lines().find(own).map(str::to_owned);
        found.ok_or_else(|| Error::NotFound("Recur's image hasn't been built here yet".into()))
    }

    /// Whether an image has what a box runs.
    async fn check_image(&self, image: &str, own: &str) -> Result<()> {
        let mine = format!("{MANAGER}={}", self.manager);
        let args = [
            "run",
            "--rm",
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            "--label",
            &mine,
            image,
            "sh",
            "-c",
            "[ -f /opt/recur/box.sh ] && [ -x /opt/recur/recur-host ] && id -u recur",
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
        let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
        if !plain(snapshot) {
            return Err(Error::NotFound(format!("snapshot {snapshot:?} not found")));
        }
        let v = match self.inspect("volume", snapshot).await {
            Err(Error::NotFound(m)) => return Err(Error::Gone(m)),
            v => v?,
        };
        match v["Labels"][IMAGE].as_str() {
            Some(image) => Ok(image.to_owned()),
            None => Err(Error::NotFound(format!("snapshot {snapshot:?} not found"))),
        }
    }

    /// Everything of a volume, with its owners.
    async fn copy_volume(&self, from: &str, to: &str, image: &str) -> Result<()> {
        let (from, to) = (format!("{from}:/from:ro"), format!("{to}:/to"));
        let mine = format!("{MANAGER}={}", self.manager);
        let args = [
            "run",
            "--rm",
            "--network",
            "none",
            "--label",
            &mine,
            "-v",
            &from,
            "-v",
            &to,
            "--user",
            "root",
            image,
            "sh",
            "-c",
            "cp -a /from/. /to/",
        ];
        self.run(&args, None, LIMIT * 5).await.map(drop)
    }

    fn name(&self, what: &str, id: &str) -> Result<String> {
        if !name_ok(id) {
            return Err(Error::NotFound(format!("sandbox {id:?} not found")));
        }
        let manager: String = self.manager.chars().take(12).collect();
        Ok(format!("recur-{what}-{manager}-{id}"))
    }

    fn outside(&self) -> String {
        let manager: String = self.manager.chars().take(12).collect();
        format!("recur-out-{manager}")
    }

    /// Its standard output.
    async fn run(
        &self,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        limit: Duration,
    ) -> Result<String> {
        let (out, err, code) = self.raw(args, stdin, limit).await?;
        match code {
            0 => Ok(out.trim().to_owned()),
            // `exec` says on standard output what kept it from running.
            _ if err.trim().is_empty() => Err(self.sort(&out)),
            _ => Err(self.sort(&err)),
        }
    }

    async fn raw(
        &self,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        limit: Duration,
    ) -> Result<(String, String, i32)> {
        let mut cmd = tokio::process::Command::new("docker");
        match &self.engine {
            Engine::Here => {}
            Engine::Context(c) => {
                cmd.args(["--context", c]);
            }
            Engine::Ssh(_, url) => {
                cmd.args(["--host", url]);
            }
        }
        let mut child = cmd
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(spawn_error)?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(mut to), Some(out), Some(err)) = pipes else {
            return Err(Error::transient("couldn't open pipes to docker"));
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
                "docker didn't respond within {} seconds",
                limit.as_secs()
            ))),
        }
    }

    /// What `docker <kind> inspect` says of one thing of this Manager's.
    async fn inspect(&self, kind: &str, name: &str) -> Result<Value> {
        let out = self.run(&[kind, "inspect", name], None, LIMIT).await?;
        let mut all: Vec<Value> = serde_json::from_str(&out).map_err(Error::transient)?;
        let one = all.pop().unwrap_or_default();
        let labels = match kind {
            "volume" | "network" => &one["Labels"],
            _ => &one["Config"]["Labels"],
        };
        if kind != "image" && labels[MANAGER] != *self.manager {
            return Err(Error::Rejected(format!(
                "{name} belongs to another Manager"
            )));
        }
        Ok(one)
    }

    /// Runs `docker <args>` that makes `name`, unless it is there.
    async fn ensure(&self, kind: &str, name: &str, args: &[&str]) -> Result<()> {
        match self.inspect(kind, name).await {
            Err(Error::NotFound(_)) => {}
            found => return found.map(|_| ()),
        }
        match self.run(args, None, LIMIT).await {
            // Another call of this one made it in between.
            Err(Error::Rejected(m)) if m.contains("already") => {
                self.inspect(kind, name).await.map(|_| ())
            }
            done => done.map(|_| ()),
        }
    }

    /// Everything of a box, in an order in which half of it is found and gone on with.
    async fn make(&self, spec: &Spec, image: &str, own: &str, from: Option<&str>) -> Result<()> {
        let id = &*spec.name;
        let name = |what| self.name(what, id);
        let (bx, gate, net) = (name("box")?, name("gate")?, name("net")?);
        let (home, rule, out) = (name("home")?, name("rule")?, self.outside());
        let mine = format!("--label {MANAGER}={}", self.manager);
        let tag = format!("{mine} --label {SANDBOX}={id}");
        // `words` are ours: names are checked, and have no space.
        let ensure = async |kind: &str, name: &str, words: String, more: &[String]| {
            let words = words.split_whitespace();
            let args: Vec<&str> = words.chain(more.iter().map(String::as_str)).collect();
            self.ensure(kind, name, &args).await
        };
        const HARD: &str = "--init --cap-drop ALL --security-opt no-new-privileges";
        const BRIDGE: &str = "com.docker.network.bridge";

        // Gates do not see each other there.
        let words = format!("network create {mine} -o {BRIDGE}.enable_icc=false {out}");
        ensure("network", &out, words, &[]).await?;
        // Isolated: not even the machine itself has an address on it.
        let isolated = format!("--internal -o {BRIDGE}.gateway_mode_ipv4=isolated");
        let words = format!("network create {tag} {isolated} {net}");
        ensure("network", &net, words, &[]).await?;
        for v in [&home, &rule] {
            ensure("volume", v, format!("volume create {tag} {v}"), &[]).await?;
        }
        if let Some(from) = from {
            // Only while nothing uses it yet: the container is what is made last.
            self.copy_volume(from, &home, image).await?;
        }
        let words = format!(
            "create {tag} --name {gate} --network {out} {HARD} --read-only --user recur \
             --memory 256m --pids-limit 64 -v {rule}:/gate -p 127.0.0.1::7000"
        );
        let run = [own, "node", "/opt/recur/gate.mjs"].map(str::to_owned);
        ensure("container", &gate, words, &run).await?;
        let join = ["network", "connect", "--alias", "gate", &net, &gate];
        match self.run(&join, None, LIMIT).await {
            Err(Error::Rejected(m)) if m.contains("already") => {}
            done => {
                done?;
            }
        }
        // KILL is to end the host, which is another user's process.
        let mut words = format!(
            "create {tag} --name {bx} --hostname {id} --network {net} --network-alias box {HARD} \
             --cap-add KILL --cpus {} --memory {m}m --memory-swap {m}m --pids-limit 4096 \
             --stop-timeout {STOP_SECONDS} -v {home}:/home/recur -e NODE_USE_ENV_PROXY=1",
            spec.size.cpus,
            m = spec.size.memory_mb,
        );
        for k in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            words += &format!(" -e {k}={PROXY}");
        }
        for k in ["NO_PROXY", "no_proxy"] {
            words += &format!(" -e {k}=localhost,127.0.0.1,::1");
        }
        let pairs = |flag: &str, pairs: &[(String, String)], prefix: &str| -> Vec<String> {
            let pairs = pairs.iter();
            pairs
                .flat_map(|(k, v)| [flag.to_owned(), format!("{prefix}{k}={v}")])
                .collect()
        };
        let mut run = pairs("-e", &spec.env, "");
        run.extend(pairs("--label", &spec.labels, USER));
        let secs = spec.max_run.as_secs().to_string();
        run.extend([image, "sh", "/opt/recur/box.sh", &secs].map(str::to_owned));
        ensure("container", &bx, words, &run).await
    }

    async fn start(&self, id: &str, run: Duration) -> Result<()> {
        let (gate, bx) = (self.name("gate", id)?, self.name("box", id)?);
        // Started without its volume, a container would get an empty one.
        for v in ["home", "rule"] {
            let volume = self.name(v, id)?;
            match self.inspect("volume", &volume).await {
                Err(Error::NotFound(_)) => {
                    return Err(Error::Gone(format!("{id}'s disk no longer exists")));
                }
                found => found?,
            };
        }
        self.run(&["start", &gate, &bx], None, LIMIT).await?;
        self.until(id, SystemTime::now() + run, true)
            .await
            .map(|_| ())
    }

    /// Moves the end of a running box to `at`, or only later.
    async fn until(&self, id: &str, at: SystemTime, earlier: bool) -> Result<SystemTime> {
        let bx = self.name("box", id)?;
        let script = until_script(at, earlier);
        let out = self
            .run(
                &["exec", "-u", "root", &bx, "sh", "-c", &script],
                None,
                LIMIT,
            )
            .await?;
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
        let stdin = Stdin {
            head: b"",
            then: Then::Bytes(text.as_bytes()),
        };
        let script = "cat > /gate/rule.new && mv /gate/rule.new /gate/rule";
        let args = ["exec", "-i", &gate, "sh", "-c", script];
        self.run(&args, Some(stdin), LIMIT).await.map(|_| ())
    }

    async fn remove(&self, kind: &str, name: &str) -> Result<()> {
        match self.inspect(kind, name).await {
            Err(Error::NotFound(_)) => return Ok(()),
            found => found?,
        };
        let args: &[&str] = match kind {
            "container" => &["rm", "-f", name],
            kind => &[kind, "rm", name],
        };
        match self.run(args, None, LIMIT).await {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(|_| ()),
        }
    }

    fn sandbox(&self, id: &str, container: &Value, disk: bool) -> Sandbox {
        let state = match container["State"]["Status"].as_str().unwrap_or_default() {
            _ if !disk => State::Lost,
            "running" => State::Running,
            "restarting" => State::Starting,
            "removing" => State::Stopping,
            "dead" => State::Lost,
            _ => State::Asleep,
        };
        let labels = container["Config"]["Labels"].as_object();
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

    /// Names of `kind`s of this Manager with the sandbox each belongs to.
    async fn tagged(&self, kind: &str) -> Result<Vec<(String, String)>> {
        let filter = format!("label={MANAGER}={}", self.manager);
        let format = match kind {
            "volume" => format!("{{{{.Name}}}} {{{{.Label {SANDBOX:?}}}}}"),
            _ => format!("{{{{.Names}}}} {{{{.Label {SANDBOX:?}}}}}"),
        };
        let mut args = vec![kind, "ls", "--filter", &filter, "--format", &format];
        if kind == "container" {
            args.push("-a");
        }
        let out = self.run(&args, None, LIMIT).await?;
        Ok(out
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(n, s)| (n.to_owned(), s.to_owned()))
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
        let user = if root { "root" } else { "recur" };
        let args = ["exec", "-i", "-u", user, &bx, "/bin/sh", "-c", &command];
        let (out, err, code) = self.raw(&args, Some(stdin), limit).await?;
        // The script has no standard error: that is the daemon's own, which did not run it.
        if code != 0 && out.is_empty() && !err.trim().is_empty() {
            return Err(self.sort(&err));
        }
        if code == 128 && out.contains("not running") {
            return Err(self.sort(&out));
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
                Err(match self.sort(&out) {
                    // A short copy with nothing said: the connection ended.
                    Error::Rejected(m) if m.is_empty() => Error::transient("the copy was cut off"),
                    e => e,
                })
            }
        }
    }
}

/// What the image is built of, beside the host: the same for Docker and Apple container.
const IMAGE_FILES: [(&str, &str); 4] = [
    ("Dockerfile", include_str!("../image/Dockerfile")),
    ("box.sh", include_str!("../image/box.sh")),
    ("fence.sh", include_str!("../image/fence.sh")),
    ("gate.mjs", include_str!("../image/gate.mjs")),
];

/// Of the image with `artifact`'s host: another for each host and each change of its files.
pub(crate) fn image_tag(artifact: &Artifact) -> String {
    let mut hash = Sha256::new();
    hash.update(&artifact.sha512);
    for (_, text) in IMAGE_FILES {
        hash.update(text);
    }
    recur_base::hex(hash.finalize())[..16].to_owned()
}

/// A folder to build the image with `artifact`'s host in.
pub(crate) async fn image_context(artifact: &Artifact) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir().map_err(Error::transient)?;
    for (name, text) in IMAGE_FILES {
        std::fs::write(dir.path().join(name), text).map_err(Error::transient)?;
    }
    let file = artifact.file().await.map_err(Error::transient)?;
    std::fs::copy(file, dir.path().join("host.tar.gz")).map_err(Error::transient)?;
    Ok(dir)
}

/// Moves a box's end to `at`, or with `earlier` false only later, and says the end.
pub(crate) fn until_script(at: SystemTime, earlier: bool) -> String {
    let at = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let floor = match earlier {
        true => "0",
        false => "$(cat /run/recur/until)",
    };
    format!(
        "umask 022; i=0; while [ ! -s /run/recur/until ] && [ $i -lt 50 ]; do i=$((i+1)); sleep 0.1; done; \
         t={at}; [ $t -lt {floor} ] && t={floor}; echo $t > /run/recur/until.new && \
         mv /run/recur/until.new /run/recur/until && echo $t"
    )
}

/// Places `len` bytes of standard input at `path` of the home folder, and what removes half of it.
pub(crate) fn place_script(path: &str, mode: u32, len: u64) -> Result<(String, String)> {
    let vars = shell::vars(&[
        ("path", path),
        ("mode", &format!("{mode:o}")),
        ("len", &len.to_string()),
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

pub(crate) struct Stdin<'a> {
    pub head: &'a [u8],
    pub then: Then<'a>,
}

pub(crate) enum Then<'a> {
    Bytes(&'a [u8]),
    File(&'a Path),
}

pub(crate) async fn tail(mut from: impl tokio::io::AsyncRead + Unpin) -> String {
    let (mut all, mut buf) = (Vec::new(), vec![0; 16 << 10]);
    while let Ok(n) = from.read(&mut buf).await {
        if n == 0 {
            break;
        }
        all.extend_from_slice(&buf[..n]);
        if all.len() > 2 * MAX_OUT {
            all.drain(..all.len() - MAX_OUT);
        }
    }
    String::from_utf8_lossy(&all[all.len().saturating_sub(MAX_OUT)..]).into_owned()
}

pub(crate) fn time(s: &str) -> Option<SystemTime> {
    let secs: u64 = s.trim().parse().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// What the daemon or a shell said at `at`, as an error of the trait. What a person can do about
/// it follows Docker's words after an empty line.
fn sort(said: &str, at: &str) -> Error {
    let said = said.trim();
    let has = |words: &[&str]| words.iter().any(|w| said.contains(w));
    if has(&["o space left", "no space"]) {
        Error::quota(format!(
            "{said}\n\n{} is out of disk space for Docker. Free up space there, then try again.",
            upper(at)
        ))
    } else if has(&["permission denied while trying to connect"]) {
        Error::Auth(format!(
            "{said}\n\nThis user doesn't have permission to use Docker on {at}. On Linux, add it to the docker group with `sudo usermod -aG docker $USER`, then sign out and back in."
        ))
    } else if has(&[
        "Cannot connect to the Docker daemon",
        "failed to connect to the docker API",
        "Is the docker daemon running",
    ]) {
        Error::transient(format!("{said}\n\n{}", not_running(at)))
    } else if has(&[
        "error during connect",
        "connection refused",
        "connection reset",
        "i/o timeout",
        "deadline exceeded",
        "broken pipe",
        "EOF",
        "not running",
        "is restarting",
        "has active endpoints",
        "volume is in use",
    ]) {
        Error::transient(said)
    } else if has(&["unable to resolve docker endpoint"]) {
        // Not that a box is gone.
        let name = said.split('"').nth(1).unwrap_or_default();
        Error::Rejected(format!(
            "{} no longer has a Docker context named {name:?}. Run `docker context ls` to list the available contexts.",
            upper(HERE)
        ))
    } else if has(&["No such", "no such", "not found"]) {
        Error::NotFound(said.to_owned())
    } else {
        Error::Rejected(said.to_owned())
    }
}

fn spawn_error(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::NotFound => Error::Rejected(format!(
            "Docker isn't installed on {HERE} (no docker command found). Install OrbStack (orbstack.dev) or Docker Desktop on a Mac, or Docker Engine on Linux, then Check again."
        )),
        _ => Error::transient(e),
    }
}

/// `at` to begin a sentence with: "This Mac", but a host's name as it is.
fn upper(at: &str) -> String {
    match at.strip_prefix("this ") {
        Some(rest) => format!("This {rest}"),
        None => at.to_owned(),
    }
}

fn not_running(at: &str) -> String {
    format!(
        "Docker isn't running on {at}. Start it (OrbStack or Docker Desktop on a Mac, `sudo systemctl start docker` on Linux), then Check again."
    )
}

/// Why an engine of `version` on `os` at `at` makes no sandboxes, and how to fix that; `None` when
/// it does.
fn too_old(version: &str, os: &str, at: &str) -> Option<String> {
    let major = version.split('.').next()?.parse::<u32>().ok();
    if major.is_some_and(|m| m >= 28) {
        return None;
    }
    let update = if os.contains("OrbStack") {
        "Update OrbStack".to_owned()
    } else if os.contains("Docker Desktop") {
        "Update Docker Desktop".to_owned()
    } else {
        format!(
            "Update Docker Engine on {at} (on Ubuntu or Debian: `sudo apt-get update && sudo apt-get install docker-ce docker-ce-cli`)"
        )
    };
    let has = match version.is_empty() {
        true => "an unknown version of Docker".to_owned(),
        false => format!("Docker {version}"),
    };
    Some(format!(
        "{} has {has}. Sandboxes need Docker 28 or newer to block access to {at} and its network. {update}, then Check again.",
        upper(at)
    ))
}

/// What an engine is, from `docker info --format '{{json .}}'`: "OrbStack, Docker 28.3.2", and
/// what its boxes run on.
fn engine(info: &str, at: &str) -> Result<(String, &'static str)> {
    let info: Value = serde_json::from_str(info).map_err(Error::transient)?;
    // Without a server `docker info` still answers with what the client knows.
    if let Some(e) = info["ServerErrors"].as_array().and_then(|e| e.first()) {
        return Err(sort(e.as_str().unwrap_or_default(), at));
    }
    let version = info["ServerVersion"].as_str().unwrap_or_default();
    let os = info["OperatingSystem"].as_str().unwrap_or_default();
    if let Some(why) = too_old(version, os, at) {
        return Err(Error::Rejected(why));
    }
    let arch = match info["Architecture"].as_str().unwrap_or_default() {
        "aarch64" | "arm64" => "arm64",
        _ => "amd64",
    };
    Ok(match os.is_empty() {
        true => (format!("Docker {version}"), arch),
        false => (format!("{os}, Docker {version}"), arch),
    })
}

/// Whether `docker` answers at `name` over ssh without a question, as the system `ssh` finds it.
/// An error is ssh's or Docker's own words, and after an empty line what to do.
async fn over_ssh(name: &SshName) -> Result<()> {
    let script = "docker version --format '{{.Server.Version}}' 2>&1";
    match name.run(script, None, LIMIT).await {
        Ok(ran) => docker_there(ran.code, &ran.text(), name.host()).map_err(Error::Rejected),
        Err(e @ SshError::Connection(_)) => {
            let next = e.next_step(name, HERE).unwrap_or_default();
            Err(Error::Rejected(format!("{e}\n\n{next}")))
        }
        Err(e) => Err(Error::transient(e)),
    }
}

/// What `docker version` said on a machine reached over ssh.
fn docker_there(code: Option<i32>, said: &str, at: &str) -> std::result::Result<(), String> {
    let said = said.trim();
    let has = |w: &str| said.to_ascii_lowercase().contains(w);
    let next = if code == Some(127) || has("command not found") || has("docker: not found") {
        format!(
            "Docker isn't installed on {at}, or isn't on the PATH for ssh commands there. Install Docker Engine there: https://docs.docker.com/engine/install/ (on Ubuntu or Debian: `curl -fsSL https://get.docker.com | sudo sh`), then Check again."
        )
    } else if has("permission denied") {
        format!(
            "The ssh user doesn't have permission to use Docker on {at}. Add it to the docker group there with `sudo usermod -aG docker $USER`, then Check again."
        )
    } else if has("cannot connect to the docker daemon") || has("is the docker daemon running") {
        format!(
            "Docker is installed on {at} but isn't running. Start it there with `sudo systemctl enable --now docker`, then Check again."
        )
    } else if code == Some(0) {
        return match too_old(said, "", at) {
            Some(why) => Err(why),
            None => Ok(()),
        };
    } else {
        format!("Make sure `docker version` works on {at} over ssh, then Check again.")
    };
    Err(format!("{said}\n\n{next}"))
}

/// A Docker context of this user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub name: String,
    pub endpoint: String,
    pub current: bool,
}

/// The Docker contexts of this user. Nothing is changed.
pub async fn contexts() -> Result<Vec<Context>> {
    let out = tokio::process::Command::new("docker")
        .args(["context", "ls", "--format", "{{json .}}"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(LIMIT, out).await {
        Ok(out) => out.map_err(spawn_error)?,
        Err(_) => return Err(Error::transient("`docker context ls` didn't respond")),
    };
    if !out.status.success() {
        return Err(sort(&String::from_utf8_lossy(&out.stderr), HERE));
    }
    Ok(parse_contexts(&String::from_utf8_lossy(&out.stdout)))
}

/// `docker context ls --format '{{json .}}'`: one object a line.
fn parse_contexts(out: &str) -> Vec<Context> {
    let line = |l: &str| {
        let v: Value = serde_json::from_str(l).ok()?;
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        let name = s("Name");
        plain(&name).then(|| Context {
            endpoint: s("DockerEndpoint"),
            current: v["Current"].as_bool().unwrap_or_default(),
            name,
        })
    };
    out.lines().filter_map(line).collect()
}

#[async_trait]
impl Driver for Docker {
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
        if let Engine::Ssh(name, _) = &self.engine {
            over_ssh(name).await?;
        }
        let info = self.run(&["info", "--format", "{{json .}}"], None, LIMIT);
        let (name, arch) = engine(&info.await?, self.at())?;
        let running = self.list().await?;
        Ok(Account {
            name,
            arch,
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
        let (image, from) = match (&spec.source, &self.image) {
            (Source::Image(i), _) if !i.is_empty() && !i.starts_with('-') => (i.clone(), None),
            (Source::Default, Some(i)) => (i.clone(), None),
            (Source::Default, None) => {
                return Err(Error::NotFound("the image wasn't built".into()));
            }
            (Source::Snapshot(s), _) => (self.image_of_snapshot(s).await?, Some(s.as_str())),
            _ => return Err(Error::Rejected("not an image".into())),
        };
        let id = &*spec.name;
        match self.inspect("container", &self.name("box", id)?).await {
            Ok(c) if c["State"]["Status"] == "running" => return self.describe(id).await,
            Ok(_) => {}
            Err(Error::NotFound(_)) => {
                self.inspect("image", &image).await?;
                let own = self.own_image().await?;
                if image != own {
                    self.check_image(&image, &own).await?;
                }
                let made = self.make(spec, &image, &own, from).await;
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
        for (name, id) in self.tagged("container").await? {
            if self.name("box", &id).ok().as_ref() != Some(&name) {
                continue;
            }
            match self.inspect("container", &name).await {
                Ok(c) => {
                    let disk = volumes.iter().any(|(v, _)| Some(v) == home(&id).as_ref());
                    out.push(self.sandbox(&id, &c, disk));
                }
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // A container that is gone, or was never made: creating it again finds its disk.
        for (name, id) in volumes {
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
        self.run(&["stop", &bx], None, LIMIT).await?;
        match self.run(&["stop", "-t", "2", &gate], None, LIMIT).await {
            Err(Error::NotFound(_)) => Ok(()),
            done => done.map(|_| ()),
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
            Err(Error::Transient { .. }) => Ok(()),
            done => done,
        }
    }

    async fn connect(&self, id: &str) -> Result<Dial> {
        let gate = self.name("gate", id)?;
        self.inspect("container", &gate).await?;
        let out = self.run(&["port", &gate, "7000/tcp"], None, LIMIT).await;
        let out = out.map_err(|e| match e {
            Error::Rejected(m) | Error::NotFound(m) => Error::transient(m),
            e => e,
        })?;
        let port = out
            .lines()
            .find_map(|l| l.strip_prefix("127.0.0.1:")?.parse().ok())
            .ok_or_else(|| Error::transient(format!("{id} has no published port")))?;
        let address = match &self.engine {
            Engine::Here => format!("ws://127.0.0.1:{port}"),
            Engine::Ssh(_, url) => remote(url, port)?,
            Engine::Context(c) => {
                let format = "{{.Endpoints.docker.Host}}";
                let args = ["context", "inspect", c, "--format", format];
                remote(&self.run(&args, None, LIMIT).await?, port)?
            }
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
        let image = c["Config"]["Image"].as_str().unwrap_or_default().to_owned();
        // Stopped, so that the copy is of one moment.
        self.sleep(id).await?;
        let mine = format!("{MANAGER}={}", self.manager);
        let of = format!("{IMAGE}={image}");
        let args = ["volume", "create", "--label", &mine, "--label", &of];
        let volume = self.run(&args, None, LIMIT).await?;
        match self
            .copy_volume(&self.name("home", id)?, &volume, &image)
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

/// Where a port published on an engine's loopback is dialed, by the engine's endpoint.
fn remote(endpoint: &str, port: u16) -> Result<String> {
    if endpoint.starts_with("unix://") {
        return Ok(format!("ws://127.0.0.1:{port}"));
    }
    if endpoint.starts_with("ssh://") {
        let name = SshName::parse(endpoint).map_err(|e| Error::Rejected(e.to_string()))?;
        return name
            .address(port)
            .map_err(|e| Error::Rejected(e.to_string()));
    }
    Err(Error::Rejected(format!(
        "Can't reach sandboxes through {endpoint}: Docker publishes their ports on that machine only. Connect the machine as a server over ssh instead."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_list_is_read_whole_and_a_commands_output_is_its_end() {
        let list = format!("[{}]", vec!["{\"rule\":\"é\"}"; 20_000].join(","));
        let read = tail(list.as_bytes()).await;
        assert_eq!(read, list);
        let out = Output::last(0, &read);
        assert!(out.text.len() <= 64 << 10 && list.ends_with(&out.text));
    }

    #[test]
    fn errors_have_a_kind() {
        for (said, want) in [
            (
                "Error response from daemon: No such container: x",
                "NotFound",
            ),
            (
                "Error response from daemon: get x: no such volume",
                "NotFound",
            ),
            (
                "Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?",
                "Transient",
            ),
            (
                "Error response from daemon: container x is not running",
                "Transient",
            ),
            ("write error: No space left on device", "Quota"),
            (
                "permission denied while trying to connect to the docker API",
                "Auth",
            ),
            ("invalid reference format", "Rejected"),
            (
                "Failed to initialize: unable to resolve docker endpoint: context \"x\": context not found: open /x: no such file or directory",
                "Rejected(\"This ",
            ),
        ] {
            assert!(
                format!("{:?}", sort(said, "this Mac")).starts_with(want),
                "{said}"
            );
        }
        let down = sort(
            "Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?",
            "box",
        )
        .to_string();
        assert!(
            down.contains("\n\nDocker isn't running on box. Start it"),
            "{down}"
        );
    }

    #[test]
    fn an_engine_says_what_it_is() {
        let info = |os: &str, v: &str| {
            serde_json::json!({"OperatingSystem": os, "ServerVersion": v, "Architecture": "aarch64"})
                .to_string()
        };
        assert_eq!(
            engine(&info("OrbStack", "28.3.2"), "this Mac").unwrap(),
            ("OrbStack, Docker 28.3.2".to_owned(), "arm64")
        );
        let old = engine(&info("Ubuntu 24.04.1 LTS", "27.0.3"), "cocode-02").unwrap_err();
        assert_eq!(
            old.to_string(),
            "cocode-02 has Docker 27.0.3. Sandboxes need Docker 28 or newer to block access to cocode-02 and its network. Update Docker Engine on cocode-02 (on Ubuntu or Debian: `sudo apt-get update && sudo apt-get install docker-ce docker-ce-cli`), then Check again."
        );
        let old = engine(&info("Docker Desktop", "27.1.0"), "this Mac").unwrap_err();
        assert!(
            old.to_string().contains("Update Docker Desktop, then"),
            "{old}"
        );
        let down = serde_json::json!({"ServerErrors": ["Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?"]});
        let down = engine(&down.to_string(), "this Mac").unwrap_err();
        assert!(matches!(down, Error::Transient { .. }), "{down:?}");
    }

    #[test]
    fn docker_over_ssh_says_what_to_do() {
        let there = |code, said: &str| docker_there(Some(code), said, "box");
        assert_eq!(there(0, "28.1.1\n"), Ok(()));
        let old = there(0, "27.0.3").unwrap_err();
        assert!(
            old.starts_with("box has Docker 27.0.3. Sandboxes need Docker 28"),
            "{old}"
        );
        for (code, said, want) in [
            (
                127,
                "sh: 1: docker: not found",
                "Docker isn't installed on box",
            ),
            (
                1,
                "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock",
                "sudo usermod -aG docker $USER",
            ),
            (
                1,
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
                "sudo systemctl enable --now docker",
            ),
            (
                2,
                "something else",
                "Make sure `docker version` works on box over ssh",
            ),
        ] {
            let got = there(code, said).unwrap_err();
            let (words, next) = got.split_once("\n\n").unwrap();
            assert_eq!(words, said);
            assert!(next.contains(want), "{got}");
        }
    }

    #[test]
    fn contexts_are_read() {
        let out = r#"{"Current":true,"Description":"","DockerEndpoint":"unix:///Users/me/.orbstack/run/docker.sock","Error":"","Name":"orbstack"}
{"Current":false,"Description":"","DockerEndpoint":"ssh://me@build-box","Error":"","Name":"build-box"}
{"Current":false,"DockerEndpoint":"unix:///x","Name":"-H"}
not json"#;
        let all = parse_contexts(out);
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[1],
            Context {
                name: "build-box".into(),
                endpoint: "ssh://me@build-box".into(),
                current: false,
            }
        );
        assert!(all[0].current);
    }

    #[test]
    fn names_are_ours_and_plain() {
        assert!(Docker::new(None, "x;y").is_err() && Docker::new(Some("-H"), "m").is_err());
        assert!(Docker::over_ssh("-oProxyCommand=x", "m").is_err());
        let d = Docker::over_ssh("me@build-box:2222", "m").unwrap();
        assert!(matches!(&d.engine, Engine::Ssh(_, url) if url == "ssh://me@build-box:2222"));
        let d = Docker::new(None, "0123456789abcdef").unwrap();
        assert_eq!(d.name("box", "a-1").unwrap(), "recur-box-0123456789ab-a-1");
        for bad in ["", "-f", "a b", "../x", "A"] {
            assert!(matches!(d.name("box", bad), Err(Error::NotFound(_))));
        }
    }

    #[test]
    fn a_port_is_dialed_where_the_engine_is() {
        assert_eq!(remote("unix:///x.sock", 7).unwrap(), "ws://127.0.0.1:7");
        assert_eq!(remote("ssh://me@box", 7).unwrap(), "ssh://me@box?port=7");
        assert_eq!(
            remote("ssh://me@box:2222", 7).unwrap(),
            "ssh://me@box:2222?port=7"
        );
        assert!(remote("tcp://10.0.0.1:2376", 7).is_err());
    }
}
