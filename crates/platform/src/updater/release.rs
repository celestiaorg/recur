//! A release artifact for another machine: found in a signed manifest and checked as an update of
//! this app is, against the same key. The signature covers the artifact's SHA-512, so another
//! machine may download it itself and be told what to expect.

use std::path::Path;
use std::time::Duration;

use super::endpoint::ARTIFACT_URL_KEY;
use super::recur::UPDATER_PUBLIC_KEY;
use super::verify::{Hasher, run_verification};
use super::{
    CheckRequest, EndpointConfig, EndpointProvider, Provider as _, Release, SignedOnly,
    UpdaterError,
};

pub struct SignedRelease {
    release: Release,
    provider: SignedOnly<EndpointProvider>,
}

impl SignedRelease {
    /// The artifact of the manifest at `url` for `platform` (`linux`, `darwin`) and `arch`
    /// (`amd64`, `arm64`), once its signature is good.
    pub async fn find(url: &str, platform: &str, arch: &str) -> Result<Self, UpdaterError> {
        Self::find_signed_with(url, platform, arch, UPDATER_PUBLIC_KEY).await
    }

    async fn find_signed_with(
        url: &str,
        platform: &str,
        arch: &str,
        key: &[u8],
    ) -> Result<Self, UpdaterError> {
        let client = recur_http::client(|b| b.connect_timeout(Duration::from_secs(30)));
        let provider = SignedOnly(
            EndpointProvider::new(EndpointConfig {
                url: url.to_owned(),
                client: Some(client),
                response_header_timeout: Some(Duration::from_secs(30)),
                ..EndpointConfig::default()
            })
            .map_err(failed)?,
        );
        let req = CheckRequest {
            // Any release is newer.
            current_version: "0.0.0".into(),
            platform: platform.to_owned(),
            arch: arch.to_owned(),
        };
        let release = provider
            .check(&req)
            .await
            .map_err(failed)?
            .ok_or_else(|| failed(format!("{url}: no release")))?;
        let v = release.verification.as_ref();
        let v = v.ok_or_else(|| failed("no digest"))?;
        if v.signature_algo != "ed25519ph" || v.digest_algo != "sha512" || v.digest.len() != 64 {
            return Err(failed("expected a signed SHA-512"));
        }
        run_verification(&v.digest, v, key)?;
        Ok(Self { release, provider })
    }

    pub fn version(&self) -> &str {
        &self.release.version
    }

    pub fn url(&self) -> &str {
        let url = self.release.metadata.get(ARTIFACT_URL_KEY);
        url.and_then(|v| v.as_str()).unwrap_or_default()
    }

    /// What the signature covers, in hex.
    pub fn sha512(&self) -> String {
        let v = self.release.verification.as_ref();
        recur_base::hex(v.map(|v| &v.digest[..]).unwrap_or_default())
    }

    /// Downloads the artifact to `dst`, which exists only once its digest is right.
    pub async fn download(&self, dst: &Path) -> Result<(), UpdaterError> {
        let part = dst.with_extension("part");
        let mut sink = Sink {
            file: std::fs::File::create(&part).map_err(failed)?,
            hasher: Hasher::for_algo("sha512")?,
        };
        let got = self
            .provider
            .download(&self.release, &mut sink, &mut |_, _| {})
            .await
            .map_err(failed);
        let checked = got.and_then(|()| {
            sink.file.sync_all().map_err(failed)?;
            match recur_base::hex(sink.hasher.finish()) == self.sha512() {
                true => std::fs::rename(&part, dst).map_err(failed),
                false => Err(failed("digest mismatch")),
            }
        });
        if checked.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        checked
    }
}

struct Sink {
    file: std::fs::File,
    hasher: Hasher,
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn failed(e: impl std::fmt::Display) -> UpdaterError {
    UpdaterError::Failed(format!("release: {e}"))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    use super::super::manifest::{ManifestOptions, write_manifest};
    use super::*;

    /// Serves `files` by name until the process ends.
    fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let mut s = s.unwrap();
                let mut buf = [0; 4096];
                let n = s.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = files
                    .iter()
                    .find(|(name, _)| req.starts_with(&format!("GET /{name}")));
                let (code, body) = body.map_or((404, &b""[..]), |(_, b)| (200, &b[..]));
                let head = format!(
                    "HTTP/1.1 {code} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                s.write_all(head.as_bytes()).unwrap();
                s.write_all(body).unwrap();
            }
        });
        base
    }

    #[tokio::test]
    async fn only_a_signed_artifact_with_its_digest_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let name = "Recur-1.2.3-host-linux-arm64.tar.gz";
        let file = dir.path().join(name);
        std::fs::write(&file, b"host").unwrap();
        let manifest = |key| {
            let opts = ManifestOptions {
                version: "1.2.3",
                name: "",
                url_prefix: "",
                key,
            };
            write_manifest(&opts, std::slice::from_ref(&file))
                .unwrap()
                .into_bytes()
        };
        let (signed, unsigned) = (manifest(Some(&key)), manifest(None));
        let find = async |manifest: &[u8], artifact: &[u8], public: &[u8]| {
            let base = serve(vec![
                ("m.json".into(), manifest.to_vec()),
                (name.into(), artifact.to_vec()),
            ]);
            let url = format!("{base}/m.json");
            SignedRelease::find_signed_with(&url, "linux", "arm64", public).await
        };
        let dst = dir.path().join("got");

        let r = find(&signed, b"host", &public).await.unwrap();
        assert_eq!(r.version(), "1.2.3");
        assert!(r.url().ends_with(name) && r.sha512().len() == 128);
        r.download(&dst).await.unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"host");
        std::fs::remove_file(&dst).unwrap();

        let r = find(&signed, b"hosT", &public).await.unwrap();
        assert!(r.download(&dst).await.is_err());
        assert!(!dst.exists() && !dst.with_extension("part").exists());
        assert!(find(&unsigned, b"host", &public).await.is_err());
        assert!(find(&signed, b"host", &[9; 32]).await.is_err());
        let shipped = find(&signed, b"host", UPDATER_PUBLIC_KEY).await;
        assert!(shipped.is_err());
    }
}
