//! What a sandbox provider does. Everything inside the box is [`crate::provision`]'s.
//!
//! A box's id is the name the Manager gave it before it was made. Making one that exists returns
//! it, so a call whose outcome is unknown is simply made again, and a box is found in
//! [`Driver::list`] by the Manager's tag when nothing was recorded.

use std::path::Path;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;

use crate::Secret;
use crate::artifact::Artifact;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// No such box, image or snapshot.
    #[error("{0}")]
    NotFound(String),
    /// It was there and cannot come back: deleted, expired, or its disk is lost.
    #[error("{0}")]
    Gone(String),
    /// A limit of the account, the plan or the machine: more time, boxes or disk than it allows.
    #[error("{message}")]
    Quota {
        message: String,
        /// When a rate limit ends.
        retry_after: Option<Duration>,
    },
    #[error("{0}")]
    Auth(String),
    /// The provider or the way to it failed; the same call may work later.
    #[error("{message}")]
    Transient {
        message: String,
        retry_after: Option<Duration>,
    },
    /// The request itself is wrong, or the driver cannot do this.
    #[error("{0}")]
    Rejected(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn transient(e: impl std::fmt::Display) -> Self {
        Self::Transient {
            message: e.to_string(),
            retry_after: None,
        }
    }

    pub fn quota(e: impl std::fmt::Display) -> Self {
        Self::Quota {
            message: e.to_string(),
            retry_after: None,
        }
    }

    /// How long to wait before the same call is made for the `attempt`th time again (from 0), or
    /// `None` when that is no use: only what is transient, and a rate limit that says when it
    /// ends. Every call of a driver may be repeated.
    pub fn retry(&self, attempt: u32) -> Option<Duration> {
        match self {
            Self::Transient { retry_after, .. } if attempt < 5 => {
                let backoff = Duration::from_millis(500 << attempt);
                Some(retry_after.map_or(backoff, |r| r.max(backoff)))
            }
            Self::Quota {
                retry_after: Some(r),
                ..
            } if attempt < 5 && *r <= Duration::from_secs(60) => Some(*r),
            _ => None,
        }
    }
}

/// Calls `f` until it works or repeating it is no use.
pub async fn retrying<T, F: Future<Output = Result<T>>>(f: impl Fn() -> F) -> Result<T> {
    let mut attempt = 0;
    loop {
        match f().await {
            Err(e) if e.retry(attempt).is_some() => {
                tracing::debug!("runners: again: {e}");
                tokio::time::sleep(e.retry(attempt).unwrap_or_default()).await;
                attempt += 1;
            }
            done => return done,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// Processes go on where they were after [`Driver::wake`].
    pub keeps_memory: bool,
    pub keeps_disk: bool,
    /// The longest a box runs at a stretch. `None` has no end.
    pub max_run: Option<Duration>,
    pub can_extend: bool,
    /// It stops at its maximum run time by itself, with no Manager running.
    pub stops_itself: bool,
    pub limits_network: bool,
    /// A connection to a sleeping box wakes it.
    pub wakes_on_dial: bool,
    pub snapshots: bool,
    /// It stops when its host ended, so that a host that is done ends the run by ending itself.
    pub stops_when_done: bool,
}

/// What the provider documents about money; nothing is made up.
#[derive(Debug, Clone, PartialEq)]
pub struct Price {
    /// What it is, and per what, in the provider's words.
    pub what: &'static str,
    pub usd: f64,
    pub per: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// Who the credentials are, in the provider's words.
    pub name: String,
    /// What its boxes run on: `amd64` or `arm64`.
    pub arch: &'static str,
    /// Boxes of this Manager that run now, and how many may (`None` is unknown).
    pub running: usize,
    pub max_running: Option<usize>,
    pub prices: Vec<Price>,
    /// Where the prices are documented.
    pub prices_url: &'static str,
    /// It runs containers only: a check found it cannot start virtual machines.
    pub no_vms: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cpus: u32,
    pub memory_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The driver's own default.
    Default,
    Image(String),
    Snapshot(String),
}

/// A file to place: `path` is absolute, or in the home folder of the box's user.
#[derive(Clone, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} bytes)", self.path, self.content.len())
    }
}

/// What a box may reach.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Network {
    pub access: Access,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    Closed,
    /// Domains, over TLS. `*.example.com` is every name below `example.com` and not itself.
    Only(Vec<String>),
    Open,
}

/// Git hosts and package registries: what a box reaches by default. Its agents run on its
/// Manager, which reaches the model providers.
pub const DEFAULT_DOMAINS: &[&str] = &[
    // Git and GitHub, whose release downloads most installers fetch.
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "*.githubusercontent.com",
    // JavaScript and TypeScript: Node, npm, Yarn, pnpm, Bun, Deno and JSR.
    "nodejs.org",
    "registry.npmjs.org",
    "registry.yarnpkg.com",
    "repo.yarnpkg.com",
    "get.pnpm.io",
    "bun.sh",
    "deno.land",
    "dl.deno.land",
    "jsr.io",
    "npm.jsr.io",
    // Python: PyPI, pip's bootstrap, uv and conda.
    "pypi.org",
    "files.pythonhosted.org",
    "bootstrap.pypa.io",
    "astral.sh",
    "conda.anaconda.org",
    "repo.anaconda.com",
    // Rust: rustup and crates.io.
    "sh.rustup.rs",
    "static.rust-lang.org",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
    // Go: its toolchains and module proxy.
    "go.dev",
    "dl.google.com",
    "proxy.golang.org",
    "sum.golang.org",
    // Ruby.
    "rubygems.org",
    "index.rubygems.org",
    "cache.ruby-lang.org",
    // Java and Kotlin: Maven Central, Gradle, Google's Maven and Temurin.
    "repo.maven.apache.org",
    "repo1.maven.org",
    "*.gradle.org",
    "maven.google.com",
    "api.adoptium.net",
    // PHP.
    "getcomposer.org",
    "packagist.org",
    "repo.packagist.org",
    // .NET.
    "dot.net",
    "builds.dotnet.microsoft.com",
    "dotnetcli.azureedge.net",
    "api.nuget.org",
    // Elixir and Erlang.
    "hex.pm",
    "repo.hex.pm",
    "builds.hex.pm",
    // Dart, Swift, Haskell, Zig and R.
    "pub.dev",
    "download.swift.org",
    "get-ghcup.haskell.org",
    "downloads.haskell.org",
    "hackage.haskell.org",
    "ziglang.org",
    "cloud.r-project.org",
    // mise, which installs most of the above.
    "mise.run",
    "mise.jdx.dev",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    /// Its id: 1 to 60 of `a-z0-9-`, starting with a letter.
    pub name: String,
    pub source: Source,
    pub size: Size,
    /// A virtual machine instead of a container, where the driver has both.
    pub vm: bool,
    pub max_run: Duration,
    pub region: Option<String>,
    pub network: Network,
    /// Not secret: anyone who can look at the box sees it.
    pub env: Vec<(String, String)>,
    pub files: Vec<File>,
    /// At most [`MAX_LABELS`], not secret.
    pub labels: Vec<(String, String)>,
}

/// Vercel has five tags, of which the driver needs two.
pub const MAX_LABELS: usize = 3;

impl Spec {
    pub(crate) fn check(&self) -> Result<()> {
        let bad = |m: &str| Err(Error::Rejected(m.to_owned()));
        if !name_ok(&self.name) {
            return bad(
                "a sandbox name must be 1 to 60 characters of a-z, 0-9 and -, starting with a letter",
            );
        }
        let label = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if self.labels.len() > MAX_LABELS || !self.labels.iter().all(|(k, v)| label(k) && label(v))
        {
            return bad(
                "labels may only contain letters, digits, -, _ and ., and there can be at most 3",
            );
        }
        let var = |k: &str| {
            k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        if !self
            .env
            .iter()
            .all(|(k, v)| var(k) && !v.contains(['\0', '\n']))
        {
            return bad("an environment variable has an invalid name or value");
        }
        if self.max_run < Duration::from_secs(60) {
            return bad("max run time must be at least a minute");
        }
        self.network.check()
    }
}

pub(crate) fn name_ok(s: &str) -> bool {
    s.len() <= 60
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Network {
    pub fn only(domains: &[&str]) -> Self {
        Self {
            access: Access::Only(domains.iter().map(|d| (*d).to_owned()).collect()),
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        let domain = |d: &str| {
            let d = d.strip_prefix("*.").unwrap_or(d);
            d.contains('.')
                && d.len() <= 253
                && d.split('.').all(|l| {
                    !l.is_empty()
                        && l.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
        };
        let only = match &self.access {
            Access::Only(d) => &d[..],
            _ => &[],
        };
        match only.iter().find(|d| !domain(d)) {
            Some(bad) => Err(Error::Rejected(format!("{bad:?} isn't a valid domain"))),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    /// On its way to sleep.
    Stopping,
    Asleep,
    /// Its disk cannot come back.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    pub id: String,
    pub state: State,
    /// When it stops unless extended. Known while it runs.
    pub expires: Option<SystemTime>,
    pub labels: Vec<(String, String)>,
}

/// How to reach the host in a box. It is good until the box sleeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dial {
    /// What `recur_remote::Target` takes.
    pub address: String,
    /// What requests must carry besides. Empty for every driver here.
    pub headers: Vec<(String, Secret)>,
}

/// A command in the box: `script` is for `/bin/sh`. It is no place for a secret: use [`File`].
#[derive(Debug, Clone)]
pub struct Exec<'a> {
    pub script: &'a str,
    pub root: bool,
    pub limit: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub code: i32,
    /// Both streams, at most the last 64 KB.
    pub text: String,
}

impl Output {
    /// Of a command's whole output, as [`Output::text`] is.
    pub(crate) fn last(code: i32, text: &str) -> Self {
        let mut from = text.len().saturating_sub(64 << 10);
        while !text.is_char_boundary(from) {
            from += 1;
        }
        Self {
            code,
            text: text[from..].to_owned(),
        }
    }
}

#[async_trait]
pub trait Driver: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// Whether the credentials work, and what the account allows.
    async fn check(&self) -> Result<Account>;

    /// What a box with `artifact`'s host starts from, made when there is none yet.
    async fn source(&self, artifact: &Artifact) -> Result<Source> {
        let _ = artifact;
        Ok(Source::Default)
    }

    /// Makes the box and starts it, with nothing of Recur's in it but what its image has. An
    /// existing box of that name is returned as it is, woken.
    async fn create(&self, spec: &Spec) -> Result<Sandbox>;

    async fn describe(&self, id: &str) -> Result<Sandbox>;

    /// Every box of this Manager, asleep or not.
    async fn list(&self) -> Result<Vec<Sandbox>>;

    /// Lets a running box run until `by` from now, when that is later than it would, and returns
    /// the end.
    async fn extend(&self, id: &str, by: Duration) -> Result<SystemTime>;

    /// Stops it and keeps its disk. The host should have ended by then ([`crate::provision::sleep`]).
    async fn sleep(&self, id: &str) -> Result<()>;

    /// Starts it again for `run` at most. Nothing in it runs but what the driver needs itself
    /// ([`crate::provision::wake`]).
    async fn wake(&self, id: &str, run: Duration) -> Result<Sandbox>;

    /// Its disk too, and what was made for it. Deleting what is not there is done.
    async fn delete(&self, id: &str) -> Result<()>;

    async fn connect(&self, id: &str) -> Result<Dial>;

    /// Replaces the rule, at once and for later wakes.
    async fn set_network(&self, id: &str, network: &Network) -> Result<()>;

    /// What boxes can start from. The box may sleep after it. Never call it on a box that has an
    /// identity: [`crate::provision::prepare`] makes one for it.
    async fn snapshot(&self, id: &str) -> Result<String>;

    async fn delete_snapshot(&self, snapshot: &str) -> Result<()>;

    async fn exec(&self, id: &str, exec: Exec<'_>) -> Result<Output>;

    /// Places files as the box's user.
    async fn put(&self, id: &str, files: &[File]) -> Result<()>;

    /// Places one large local file.
    async fn upload(&self, id: &str, from: &Path, path: &str) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn spec() -> Spec {
        Spec {
            name: "box-1".into(),
            source: Source::Default,
            size: Size {
                cpus: 2,
                memory_mb: 4096,
            },
            vm: false,
            max_run: Duration::from_secs(600),
            region: None,
            network: Network::only(DEFAULT_DOMAINS),
            env: vec![("A".into(), "b c".into())],
            files: Vec::new(),
            labels: vec![("workspace".into(), "w-1".into())],
        }
    }

    #[test]
    fn what_a_spec_may_say() {
        spec().check().unwrap();
        let bad = |f: &dyn Fn(&mut Spec)| {
            let mut s = spec();
            f(&mut s);
            assert!(matches!(s.check(), Err(Error::Rejected(_))), "{s:?}");
        };
        for name in ["", "-x", "a b", "a;b", "A", "../a", "1a", &"a".repeat(61)] {
            bad(&|s| s.name = name.into());
        }
        bad(&|s| s.labels = vec![("a".into(), "x y".into())]);
        bad(&|s| s.labels = vec![("a".into(), "b".into()); 4]);
        bad(&|s| s.env = vec![("A=B".into(), String::new())]);
        bad(&|s| s.env = vec![("A".into(), "x\ny".into())]);
        bad(&|s| s.max_run = Duration::from_secs(1));
        for d in [
            "localhost",
            "a..b",
            "http://x.y",
            "*",
            "a.*.b",
            "x y.z",
            "Ex.com",
        ] {
            bad(&|s| s.network = Network::only(&[d]));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_what_may_work_later_is_repeated() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let run = async |errors: &[Error]| {
            calls.store(0, std::sync::atomic::Ordering::SeqCst);
            let done = retrying(|| async {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as usize;
                errors.get(n).cloned().map_or(Ok(()), Err)
            })
            .await;
            (done, calls.load(std::sync::atomic::Ordering::SeqCst))
        };
        let t = || Error::transient("x");
        assert_eq!(run(&[t(), t()]).await, (Ok(()), 3));
        assert_eq!(run(&vec![t(); 20]).await, (Err(t()), 6));
        for e in [
            Error::NotFound(String::new()),
            Error::Gone(String::new()),
            Error::Auth(String::new()),
            Error::quota(""),
            Error::Rejected(String::new()),
        ] {
            assert_eq!(run(std::slice::from_ref(&e)).await, (Err(e.clone()), 1));
        }
        let limited = Error::Quota {
            message: String::new(),
            retry_after: Some(Duration::from_secs(5)),
        };
        assert_eq!(run(&[limited]).await, (Ok(()), 2));
    }
}
