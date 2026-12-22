//! The `recur-host` to put on a machine: `recur-host` and `recur-cli` in one folder of a
//! `.tar.gz`.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use recur_platform::updater::SignedRelease;
use sha2::{Digest as _, Sha512};

#[derive(Clone)]
pub struct Artifact {
    pub version: String,
    /// `recur_remote::PROTOCOL` of that version.
    pub protocol: u32,
    /// Of the archive, in hex. Release signatures cover this one.
    pub(crate) sha512: String,
    pub(crate) url: Option<String>,
    from: From,
}

#[derive(Clone)]
enum From {
    Release(std::sync::Arc<SignedRelease>, PathBuf),
    Local(std::sync::Arc<tempfile::TempDir>),
    #[cfg(test)]
    Nothing,
}

/// Versions are file names there.
pub(crate) fn plain(version: &str) -> bool {
    !version.is_empty()
        && !version.starts_with(['.', '-'])
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
}

/// Where a release says what its hosts are.
pub fn manifest_url(version: &str) -> String {
    format!("https://github.com/celestiaorg/recur/releases/download/v{version}/host-manifest.json")
}

impl Artifact {
    /// The release `version`, which must be this device's own, as the signed manifest at
    /// `manifest_url` has it. Nothing is downloaded yet; `cache` is where it would go.
    pub async fn release(
        manifest_url: &str,
        version: &str,
        protocol: u32,
        os: &str,
        arch: &str,
        cache: &Path,
    ) -> Result<Self, String> {
        let r = SignedRelease::find(manifest_url, os, arch)
            .await
            .map_err(|e| e.to_string())?;
        if r.version() != version || !plain(version) {
            return Err(format!(
                "{manifest_url} is for version {}, not {version}",
                r.version()
            ));
        }
        Ok(Self {
            version: version.to_owned(),
            protocol,
            sha512: r.sha512(),
            url: Some(r.url().to_owned()).filter(|u| u.starts_with("https://")),
            from: From::Release(std::sync::Arc::new(r), cache.to_owned()),
        })
    }

    /// Binaries of this machine, for development: `dir` has `recur-host` and `recur-cli` for the
    /// machine they go to.
    pub fn local(dir: &Path, version: &str, protocol: u32) -> Result<Self, String> {
        if !plain(version) {
            return Err(format!("{version:?} isn't a valid version"));
        }
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = tmp.path().join("host.tar.gz");
        let out = std::process::Command::new("tar")
            // macOS's tar would add its own entries for extended attributes.
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&file)
            .arg("-C")
            .arg(dir)
            .args(["./recur-host", "./recur-cli"])
            .output()
            .map_err(|e| format!("tar: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(Self {
            version: version.to_owned(),
            protocol,
            sha512: sha512(&file).map_err(|e| e.to_string())?,
            url: None,
            from: From::Local(std::sync::Arc::new(tmp)),
        })
    }

    /// The archive on this machine, downloaded and checked when it is not here yet.
    pub async fn file(&self) -> Result<PathBuf, String> {
        match &self.from {
            From::Local(dir) => Ok(dir.path().join("host.tar.gz")),
            From::Release(r, cache) => {
                let path = cache.join(format!("recur-host-{}.tar.gz", &self.sha512[..32]));
                if sha512(&path).is_ok_and(|s| s == self.sha512) {
                    return Ok(path);
                }
                std::fs::create_dir_all(cache).map_err(|e| e.to_string())?;
                r.download(&path).await.map_err(|e| e.to_string())?;
                Ok(path)
            }
            #[cfg(test)]
            From::Nothing => Err("no file".into()),
        }
    }

    #[cfg(test)]
    pub fn for_test(version: &str, protocol: u32) -> Self {
        Self {
            version: version.into(),
            protocol,
            sha512: "0".repeat(128),
            url: None,
            from: From::Nothing,
        }
    }
}

fn sha512(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha512::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        match f.read(&mut buf)? {
            0 => return Ok(recur_base::hex(h.finalize())),
            n => h.update(&buf[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_file_names() {
        assert!(plain("0.7.2+commit.ab12") && plain("1.0.0-rc.1"));
        for bad in ["", "..", "-rf", "a/b", "a b", "$(x)", ".x"] {
            assert!(!plain(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn local_binaries_are_packed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Artifact::local(dir.path(), "1.0.0", 1).is_err());
        for f in ["recur-host", "recur-cli"] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        let a = Artifact::local(dir.path(), "1.0.0", 1).unwrap();
        let file = a.file().await.unwrap();
        assert_eq!(sha512(&file).unwrap(), a.sha512);
        let out = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(file)
            .output();
        let out = String::from_utf8(out.unwrap().stdout).unwrap();
        assert_eq!(out, "./recur-host\n./recur-cli\n");
    }
}
