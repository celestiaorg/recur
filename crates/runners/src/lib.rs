//! How a runner is made out of nothing (`docs/places.md`): `recur-host` installed over ssh, and
//! sandboxes from a driver. It ends at an address, a device token and a machine id, and knows no
//! projects, workspaces or saves.

pub mod apple;
mod artifact;
pub mod docker;
pub mod driver;
pub mod e2b;
pub mod firecrab;
pub mod incus;
pub mod instabox;
pub mod provision;
mod relay;
mod shell;
pub mod sprites;
pub mod ssh;
pub mod vercel;

pub use artifact::{Artifact, manifest_url};

/// A credential, which no `Debug` shows.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("…")
    }
}

/// A paired runner that answers: what `recur_remote` connects with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    pub address: String,
    pub token: Secret,
    /// Its permanent machine id.
    pub machine: String,
}
