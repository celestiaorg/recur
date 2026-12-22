//! The Manager's CA for its model proxy: made once, its key in the data dir (0600) and never in
//! a box, which trusts its certificate. It signs a certificate for each model host on demand.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, date_time_ymd,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;

const CERT: &str = "ca.pem";
const KEY: &str = "ca.key";

pub(crate) struct Ca {
    issuer: Issuer<'static, KeyPair>,
    /// What a box trusts.
    pub pem: String,
    leaves: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

/// The CA's name and kind; its certificate is made of these once, and they sign as it.
fn params() -> CertificateParams {
    let mut p = CertificateParams::default();
    p.distinguished_name
        .push(DnType::CommonName, "Recur Manager model proxy");
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = date_time_ymd(2026, 1, 1);
    p.not_after = date_time_ymd(2100, 1, 1);
    p
}

impl Ca {
    /// The CA in `dir`, made there when it is not.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let err =
            |e: &dyn std::fmt::Display| format!("the model proxy's CA in {}: {e}", dir.display());
        let (cert, key) = (dir.join(CERT), dir.join(KEY));
        let (pem, key) = match (
            std::fs::read_to_string(&cert),
            std::fs::read_to_string(&key),
        ) {
            (Ok(pem), Ok(key)) => (pem, KeyPair::from_pem(&key).map_err(|e| err(&e))?),
            _ => {
                let key = KeyPair::generate().map_err(|e| err(&e))?;
                let pem = params().self_signed(&key).map_err(|e| err(&e))?.pem();
                std::fs::create_dir_all(dir).map_err(|e| err(&e))?;
                // A NamedTempFile is created 0600.
                let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| err(&e))?;
                tmp.write_all(key.serialize_pem().as_bytes())
                    .map_err(|e| err(&e))?;
                tmp.persist(dir.join(KEY)).map_err(|e| err(&e.error))?;
                std::fs::write(&cert, &pem).map_err(|e| err(&e))?;
                (pem, key)
            }
        };
        Ok(Self {
            issuer: Issuer::new(params(), key),
            pem,
            leaves: Mutex::default(),
        })
    }

    /// A certificate for `host`, signed by this CA.
    pub fn leaf(&self, host: &str, provider: &CryptoProvider) -> Option<Arc<CertifiedKey>> {
        if let Some(c) = self.leaves.lock().get(host) {
            return Some(Arc::clone(c));
        }
        let made = (|| {
            let key = KeyPair::generate().ok()?;
            let mut p = CertificateParams::new(vec![host.to_owned()]).ok()?;
            p.distinguished_name.push(DnType::CommonName, host);
            p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            p.use_authority_key_identifier_extension = true;
            p.not_before = date_time_ymd(2026, 1, 1);
            p.not_after = date_time_ymd(2036, 1, 1);
            let cert = p.signed_by(&key, &self.issuer).ok()?;
            let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
            let signer = provider.key_provider.load_private_key(der).ok()?;
            Some(Arc::new(CertifiedKey::new(
                vec![CertificateDer::from(cert.der().to_vec())],
                signer,
            )))
        })();
        if let Some(c) = &made {
            self.leaves.lock().insert(host.to_owned(), Arc::clone(c));
        }
        made
    }
}
