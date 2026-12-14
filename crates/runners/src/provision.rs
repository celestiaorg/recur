//! A sandbox's inside, whatever the provider: the host, its identity and one paired device, and
//! starting it. It ends when the host answers.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::artifact::Artifact;
use crate::driver::{
    Access, Dial, Driver, Error, Exec, File, Network, Output, Result, Sandbox, Source, Spec, State,
    retrying,
};
use crate::ssh::SshName;
use crate::{Runner, Secret, shell};

/// Inside the box, where only the provider's way in reaches it.
pub const PORT: u16 = 7391;
/// Inside the box, on loopback: the proxy its agent CLIs are given, which takes their model
/// connections to the Manager (`docs/places.md`, Sandboxes).
pub const MODEL_PORT: u16 = 7392;
/// Below the box's home: the certificate of the Manager's model proxy, which its CLIs trust.
pub const MODEL_CA: &str = ".recur-model-ca.pem";

/// `~/.recur-env`, read before the host starts: what its agents are told, and how they reach
/// their models (both proxies to [`MODEL_PORT`], what they were before as `RECUR_GATE`; the
/// host's own requests too, and GitHub's for `gh` and `git`, whose SSH remotes go over HTTPS since
/// no key is in the box). Codex takes `HTTP_PROXY` for its WebSocket. Loopback (MCP, the Cursor
/// bridge) is never proxied.
pub const BOX_ENV: &str = r#"export RECUR_SANDBOX=1 DISABLE_AUTOUPDATER=1 OPENCODE_DISABLE_AUTOUPDATE=1
export RECUR_GATE="${HTTPS_PROXY:-}"
export HTTPS_PROXY=http://127.0.0.1:7392 https_proxy=http://127.0.0.1:7392
export HTTP_PROXY=http://127.0.0.1:7392 http_proxy=http://127.0.0.1:7392
export NO_PROXY=127.0.0.1,localhost,::1 no_proxy=127.0.0.1,localhost,::1
export NODE_EXTRA_CA_CERTS="$HOME/.recur-model-ca.pem" PATH="$HOME/.recur-bin:$HOME/.local/bin:$HOME/.local/share/mise/shims:$PATH"
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=url.https://github.com/.insteadOf GIT_CONFIG_VALUE_0=git@github.com: GIT_CONFIG_KEY_1=url.https://github.com/.insteadOf GIT_CONFIG_VALUE_1=ssh://git@github.com/
for c in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt; do
  [ -f "$c" ] && cat "$c" "$NODE_EXTRA_CA_CERTS" > "$HOME/.recur-certs.pem" 2>/dev/null     && export SSL_CERT_FILE="$HOME/.recur-certs.pem" GIT_SSL_CAINFO="$HOME/.recur-certs.pem" && break
done
[ -e "$HOME/.claude.json" ] || printf '{"hasCompletedOnboarding":true,"autoUpdates":false}' > "$HOME/.claude.json"
"#;
const STEP: Duration = Duration::from_secs(600);
const ANSWER: Duration = Duration::from_secs(60);

/// Who a box is and who may talk to it. The Manager makes it and records it before the box, so a
/// crash in between loses neither; the token never enters the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub machine: String,
    pub token: Secret,
}

impl Identity {
    pub fn new() -> Self {
        Self {
            machine: random(16),
            token: Secret::new(random(32)),
        }
    }

    /// What `recur-host --provision` reads.
    fn file(&self, device: &str) -> File {
        let hash = recur_base::hex(Sha256::digest(self.token.expose().as_bytes()));
        File {
            path: ".recur-identity".into(),
            content: json!({
                "machineId": self.machine, "deviceName": device, "tokenHash": hash,
            })
            .to_string()
            .into_bytes(),
            mode: 0o600,
        }
    }
}

impl Default for Identity {
    fn default() -> Self {
        Self::new()
    }
}

fn random(bytes: usize) -> String {
    let mut b = vec![0; bytes];
    getrandom::fill(&mut b).expect("the OS random source");
    recur_base::hex(b)
}

/// Makes the box `spec` describes a runner. Called again after a failure or a crash, with the same
/// spec and identity, it goes on where it was.
pub async fn create(
    driver: &dyn Driver,
    spec: &Spec,
    artifact: &Artifact,
    identity: &Identity,
    device: &str,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<Runner> {
    progress("Creating the sandbox");
    retrying(|| driver.create(spec)).await?;
    running(driver, &spec.name).await?;
    if !has(driver, &spec.name, artifact).await? {
        let taken = retrying(|| sh(driver, &spec.name, TAKEN, false)).await?;
        if taken.code != 0 {
            // Packages are not among what the box may reach later; nothing of the user's is in it
            // yet.
            open(driver, &spec.name).await?;
        }
        install(driver, &spec.name, artifact, progress).await?;
    }
    retrying(|| driver.set_network(&spec.name, &spec.network)).await?;
    let mut files = spec.files.clone();
    files.push(identity.file(device));
    retrying(|| driver.put(&spec.name, &files)).await?;
    progress("Starting the host");
    start(driver, &spec.name).await?;
    let dial = answers(driver, &spec.name).await?;
    Ok(Runner {
        address: dial.address,
        token: identity.token.clone(),
        machine: identity.machine.clone(),
    })
}

/// A project that boxes of a snapshot have already.
pub struct Project<'a> {
    /// A folder's name.
    pub folder: &'a str,
    /// A bundle of its branches, on this machine.
    pub bundle: &'a Path,
    pub branch: &'a str,
    /// Its remote, which has no secret in it; empty for none.
    pub remote: &'a str,
    /// What sets a workspace up; its caches are what a start gains.
    pub setup: &'a str,
}

/// Where the box has the project of a snapshot, below its user's home, and what says so: the host
/// takes a checkout for the project only where this is (`recur-services`, `project_install.rs`).
const PREPARED: &str = "recur-prepared";

/// A snapshot to start boxes of this `artifact` from: the host and what it needs, with `project`
/// set up, and no identity. `spec` names a box of its own, which is deleted. Its network rule
/// holds while the project's setup runs, and nothing else of a person's is in it.
pub async fn prepare(
    driver: &dyn Driver,
    spec: &Spec,
    artifact: &Artifact,
    project: Option<&Project<'_>>,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<String> {
    let made = async {
        progress("Creating the sandbox");
        retrying(|| driver.create(spec)).await?;
        running(driver, &spec.name).await?;
        if !has(driver, &spec.name, artifact).await? {
            open(driver, &spec.name).await?;
            install(driver, &spec.name, artifact, progress).await?;
        }
        if let Some(p) = project {
            retrying(|| driver.set_network(&spec.name, &spec.network)).await?;
            set_up(driver, &spec.name, p, progress).await?;
        }
        // A box that had an identity must not pass it on, whatever it was used for.
        must(driver, &spec.name, SCRUB, false).await?;
        progress("Taking a snapshot");
        driver.snapshot(&spec.name).await
    };
    let made = made.await;
    let deleted = retrying(|| driver.delete(&spec.name)).await;
    let made = made?;
    deleted.map(|()| made)
}

async fn set_up(
    driver: &dyn Driver,
    id: &str,
    p: &Project<'_>,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<()> {
    progress("Sending the project");
    retrying(|| driver.upload(id, p.bundle, ".recur-project.bundle")).await?;
    let vars = [
        ("folder", p.folder),
        ("branch", p.branch),
        ("remote", p.remote),
        ("setup", p.setup),
        ("prepared", PREPARED),
    ];
    let vars =
        shell::vars(&vars).ok_or_else(|| Error::Rejected("a name contains a NUL byte".into()))?;
    progress("Setting up the project");
    let script = format!("{vars}{SET_UP}");
    must(driver, id, &script, false).await
}

/// The setup command may fail, as it may need what only a workspace has: what it left is what a
/// later one gains.
const SET_UP: &str = r#"
case "$folder" in ""|*/*|.*|-*) echo "not a folder"; exit 1;; esac
umask 022
mkdir -p "$HOME/Recur" && cd "$HOME/Recur" && rm -rf "./$folder" || exit 1
git clone -q -b "$branch" -- "$HOME/.recur-project.bundle" "$folder" 2>&1 || exit 1
rm -f "$HOME/.recur-project.bundle"
cd "$folder" || exit 1
git fetch -q --update-head-ok . "+refs/remotes/origin/*:refs/heads/*" 2>/dev/null
git branch -q -D HEAD 2>/dev/null
if [ -n "$remote" ]; then git remote set-url origin "$remote"; else git remote remove origin; fi
if [ -n "$setup" ]; then
  wt="$HOME/.recur/prepare"
  rm -rf "$wt" && mkdir -p "$HOME/.recur" && git worktree add -q --detach "$wt" "$branch" || exit 1
  (cd "$wt" && export RECUR_SANDBOX=1 PATH="$HOME/.local/bin:$HOME/.local/share/mise/shims:$PATH" && RECUR_WORKTREE="$wt" RECUR_ROOT="$HOME/Recur/$folder" timeout 480 sh -c "$setup") </dev/null >/dev/null 2>&1
  git worktree remove --force "$wt" 2>/dev/null || rm -rf "$wt"
fi
: > "$(git rev-parse --git-dir)/$prepared"
"#;

/// Wakes a sleeping box and starts its host again, `artifact`'s where it has another (see
/// [`update`]). The address may be another one than before.
pub async fn wake(
    driver: &dyn Driver,
    id: &str,
    run: Duration,
    artifact: Option<&Artifact>,
) -> Result<Dial> {
    raise(driver, id, run, artifact, START).await
}

/// [`wake`] with a host that begins nothing by itself: no chat goes on and no schedule runs.
pub async fn wake_quietly(
    driver: &dyn Driver,
    id: &str,
    run: Duration,
    artifact: Option<&Artifact>,
) -> Result<Dial> {
    let quiet = format!("export RECUR_SANDBOX_QUIET=1\n{START}");
    raise(driver, id, run, artifact, &quiet).await
}

async fn raise(
    driver: &dyn Driver,
    id: &str,
    run: Duration,
    artifact: Option<&Artifact>,
    start: &str,
) -> Result<Dial> {
    retrying(|| driver.wake(id, run)).await?;
    running(driver, id).await?;
    if let Some(a) = artifact
        && let Err(e) = update(driver, id, a, &|_| {}).await
    {
        tracing::info!("runners: {id} keeps its host: {e}");
    }
    begin(driver, id, start).await
}

/// Has a box that runs run `artifact`'s host when its own is older, and says whether it was
/// replaced: then [`restart`] starts it. The host there stops only when no agent works, and its
/// terminals go on in the new one. The network rule stays as it is, so packages that a newer host
/// needs and the rule keeps out fail it, and the old host runs on.
pub async fn update(
    driver: &dyn Driver,
    id: &str,
    artifact: &Artifact,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<bool> {
    // Says the version there when it is another one.
    let ask = format!(
        r#"[ -n "$host" ] || exit 1
v=$("$host/recur-host" --version 2>/dev/null) || exit 1
[ "$v" = {} ] || {{ echo "$v"; exit 1; }}"#,
        shell::quote(&artifact.version)
    );
    let out = retrying(|| sh(driver, id, &ask, false)).await?;
    // An older host can't open the store of a newer one.
    if out.code == 0 || !recur_platform::updater::is_newer(&artifact.version, out.text.trim()) {
        return Ok(false);
    }
    install(driver, id, artifact, progress).await?;
    Ok(true)
}

/// Starts the host of a box that runs, after [`update`].
pub async fn restart(driver: &dyn Driver, id: &str) -> Result<Dial> {
    begin(driver, id, START).await
}

async fn begin(driver: &dyn Driver, id: &str, start: &str) -> Result<Dial> {
    let env = [env_file()];
    retrying(|| driver.put(id, &env)).await?;
    must(driver, id, start, false).await?;
    answers(driver, id).await
}

/// [`BOX_ENV`], which a newer Manager may have changed.
pub fn env_file() -> File {
    File {
        path: ".recur-env".into(),
        content: BOX_ENV.as_bytes().to_vec(),
        mode: 0o600,
    }
}

/// Ends the host, so that everything is on disk, and puts the box to sleep.
pub async fn sleep(driver: &dyn Driver, id: &str) -> Result<()> {
    if driver.describe(id).await?.state == State::Running {
        // The host may not run, or the box may be on its way down.
        if let Err(e) = sh(driver, id, STOP, false).await {
            tracing::debug!("runners: {id}: {e}");
        }
    }
    retrying(|| driver.sleep(id)).await
}

async fn running(driver: &dyn Driver, id: &str) -> Result<Sandbox> {
    let until = Instant::now() + STEP;
    loop {
        let s = retrying(|| driver.describe(id)).await?;
        match s.state {
            State::Running => return Ok(s),
            State::Lost => return Err(Error::Gone(format!("{id} is lost"))),
            State::Asleep => return Err(Error::transient(format!("{id} went to sleep"))),
            State::Starting | State::Stopping if Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            _ => return Err(Error::transient(format!("{id} didn't start"))),
        }
    }
}

/// `$HOME/.recur-host`, or where an image has it.
const FIND: &str = r#"
for d in "$HOME/.recur-host" /opt/recur; do
  [ -x "$d/recur-host" ] && host="$d" && break
done
data="${XDG_CONFIG_HOME:-$HOME/.config}/Recur"
"#;

const NEEDS: &str = r#"
need=
command -v git >/dev/null 2>&1 || need="$need git"
command -v ps >/dev/null 2>&1 || need="$need procps"
[ -e /etc/ssl/certs/ca-certificates.crt ] || need="$need ca-certificates"
ls /usr/lib/*/libjavascriptcoregtk-6.0.so.1 >/dev/null 2>&1 || need="$need libjavascriptcoregtk-6.0-1"
# Nobody in a box is root later: what toolchains need to compile and link is put in now.
build=
command -v cc >/dev/null 2>&1 || build=1
# Shipped bundle prompts (Chat's review, fix checks) run python3 in the box.
py=
command -v python3 >/dev/null 2>&1 || py=python3
[ -z "$need$build$py" ] && exit 0
if command -v apt-get >/dev/null 2>&1; then
  [ -n "$build" ] && need="$need build-essential pkg-config libssl-dev"
  need="$need $py"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq >/dev/null && apt-get install -y -qq --no-install-recommends $need >/dev/null
elif [ -n "$need" ]; then
  echo "missing:$need, and this image has no apt"; exit 1
elif command -v dnf >/dev/null 2>&1; then
  dnf install -y -q gcc gcc-c++ make pkgconf-pkg-config openssl-devel $py >/dev/null 2>&1 || true
fi
"#;

/// A host with an identity ran here, so that its packages are here too.
const TAKEN: &str = r#"[ -e "$data/remote.json" ]"#;

const SCRUB: &str = r#"
[ -n "$host" ] && "$host/recur-cli" host stop >/dev/null 2>&1
rm -rf "$data" "$HOME/.recur-identity" "$HOME/.recur-env" "$HOME/.gitconfig" "$HOME/.recur-host.tar.gz" "$HOME/.recur/worktrees" "$HOME/.bash_history"
"#;

const STOP: &str = r#"[ -n "$host" ] && "$host/recur-cli" host stop"#;

/// Started once, whoever calls: a host that runs is left alone, and one that crashes starts again.
const START: &str = r#"
[ -n "$host" ] || { echo "no recur-host in this box"; exit 1; }
"$host/recur-cli" host status --json >/dev/null 2>&1 && exit 0
mkdir -p "$data/logs"
[ -f "$HOME/.recur-env" ] && . "$HOME/.recur-env"
loop='n=0; while [ $n -lt 20 ]; do "$0" "$@" && exit; n=$((n+1)); sleep 2; done'
cd "$HOME"
# What agents make is made as by anyone's.
umask 022
setsid sh -c "$loop" "$host/recur-host" --listen "0.0.0.0:$port" --allow-unencrypted \
  --provision "$HOME/.recur-identity" </dev/null >>"$data/logs/host.out.log" 2>&1 &
i=0
while [ $i -lt 100 ]; do
  "$host/recur-cli" host status --json >/dev/null 2>&1 && exit 0
  i=$((i+1)); sleep 0.2
done
tail -n 5 "$data/logs/host.out.log"
exit 1
"#;

async fn sh(driver: &dyn Driver, id: &str, script: &str, root: bool) -> Result<Output> {
    let script = format!("umask 077\nport={PORT}\n{FIND}{script}");
    let exec = Exec {
        script: &script,
        root,
        limit: STEP,
    };
    driver.exec(id, exec).await
}

async fn must(driver: &dyn Driver, id: &str, script: &str, root: bool) -> Result<()> {
    let out = retrying(|| sh(driver, id, script, root)).await?;
    match out.code {
        0 => Ok(()),
        // EX_TEMPFAIL
        75 => Err(Error::transient(out.text.trim())),
        _ if out.text.contains("No space left") => Err(Error::quota(out.text.trim())),
        _ => Err(Error::Rejected(out.text.trim().to_owned())),
    }
}

async fn has(driver: &dyn Driver, id: &str, artifact: &Artifact) -> Result<bool> {
    let version = shell::quote(&artifact.version);
    let have = format!(r#"[ -n "$host" ] && [ "$("$host/recur-host" --version)" = {version} ]"#);
    let out = retrying(|| sh(driver, id, &have, false)).await?;
    Ok(out.code == 0)
}

async fn open(driver: &dyn Driver, id: &str) -> Result<()> {
    let open = Network {
        access: Access::Open,
    };
    retrying(|| driver.set_network(id, &open)).await
}

async fn install(
    driver: &dyn Driver,
    id: &str,
    artifact: &Artifact,
    progress: &(dyn Fn(&str) + Send + Sync),
) -> Result<()> {
    let version = shell::quote(&artifact.version);
    progress("Installing host dependencies");
    must(driver, id, NEEDS, true).await?;
    progress("Copying the host");
    let file = artifact.file().await.map_err(Error::transient)?;
    retrying(|| driver.upload(id, &file, ".recur-host.tar.gz")).await?;
    let unpack = format!(
        r#"
cd "$HOME" && rm -rf .recur-host.new && mkdir .recur-host.new || exit 1
[ "$(sha512sum < .recur-host.tar.gz | cut -d ' ' -f 1)" = {sha} ] || {{ echo "the copy is not whole"; exit 1; }}
tar -xzf .recur-host.tar.gz -C .recur-host.new --strip-components=1 || exit 1
[ "$(.recur-host.new/recur-host --version)" = {version} ] || exit 1
if [ -n "$host" ] && "$host/recur-cli" host status --json >/dev/null 2>&1; then
  out=$("$host/recur-cli" host stop --if-idle 2>&1) || {{ echo "$out"; exit 75; }}
fi
rm -rf .recur-host .recur-host.tar.gz && mv .recur-host.new .recur-host
"#,
        sha = shell::quote(&artifact.sha512),
    );
    must(driver, id, &unpack, false).await
}

async fn start(driver: &dyn Driver, id: &str) -> Result<()> {
    must(driver, id, START, false).await
}

/// Waits until the host answers where a client would dial it.
async fn answers(driver: &dyn Driver, id: &str) -> Result<Dial> {
    let dial = retrying(|| driver.connect(id)).await?;
    let client = recur_http::client(|b| {
        b.timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
    });
    let until = Instant::now() + ANSWER;
    loop {
        let why = match health(&client, &dial).await {
            Ok(true) => return Ok(dial),
            Ok(false) => "something else is answering on that port".to_owned(),
            Err(e) => e,
        };
        if Instant::now() > until {
            return Err(Error::transient(format!("{id} isn't responding: {why}")));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn health(client: &reqwest::Client, dial: &Dial) -> std::result::Result<bool, String> {
    let recur = |v: serde_json::Value| v["product"] == "recur";
    let url = match dial.address.split_once("://") {
        Some(("ws", rest)) => format!("http://{rest}/health"),
        Some(("wss", rest)) => format!("https://{rest}/health"),
        // A Docker host's loopback.
        _ => {
            let (name, port) = SshName::of_address(&dial.address).map_err(|e| e.to_string())?;
            let get = "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
            let got = name.exchange(port, get.as_bytes()).await;
            let got = got.map_err(|e| e.to_string())?;
            let got = String::from_utf8_lossy(&got);
            let body = got.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            return Ok(serde_json::from_str(body).is_ok_and(recur));
        }
    };
    let mut req = client.get(&url);
    for (k, v) in &dial.headers {
        req = req.header(k, v.expose());
    }
    let res = req.send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(res.status().to_string());
    }
    Ok(res.json().await.is_ok_and(recur))
}

/// `source` of a spec, when there is a snapshot.
pub fn from_snapshot(spec: &Spec, snapshot: &str) -> Spec {
    Spec {
        source: Source::Snapshot(snapshot.to_owned()),
        ..spec.clone()
    }
}
