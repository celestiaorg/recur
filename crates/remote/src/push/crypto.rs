//! Web Push encryption (RFC 8291, `aes128gcm`) and VAPID (RFC 8292).

use aws_lc_rs::agreement::{self, ECDH_P256, PrivateKey, UnparsedPublicKey};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use aws_lc_rs::{aead, hkdf};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;

/// One record: the payload, its delimiter and the tag fit in what every push service takes.
const RECORD: u32 = 4096;
const TAG: usize = 16;
pub(super) const MAX_PAYLOAD: usize = RECORD as usize - TAG - 1;
const PUBLIC_KEY: usize = 65;
const AUTH: usize = 16;
const JWT_TTL_SECS: u64 = 12 * 3600;

/// Who a push service can contact about this sender; it must be a URL or an email address.
const VAPID_SUBJECT: &str = "https://recur.build";

/// A browser's encryption keys from its push subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Keys {
    p256dh: Vec<u8>,
    auth: Vec<u8>,
}

impl Keys {
    /// Reads the base64url values `PushSubscription.toJSON()` has.
    pub fn parse(p256dh: &str, auth: &str) -> Option<Self> {
        let decode = |s: &str| B64.decode(s.trim_end_matches('=')).ok();
        let keys = Self {
            p256dh: decode(p256dh)?,
            auth: decode(auth)?,
        };
        let point = keys.p256dh.len() == PUBLIC_KEY && keys.p256dh[0] == 4;
        (point && keys.auth.len() == AUTH).then_some(keys)
    }
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive(salt: &[u8], secret: &[u8], info: &[&[u8]], n: usize) -> Result<Vec<u8>, Unspecified> {
    let mut out = vec![0; n];
    hkdf::Salt::new(hkdf::HKDF_SHA256, salt)
        .extract(secret)
        .expand(info, Len(n))?
        .fill(&mut out)?;
    Ok(out)
}

/// The request body for `payload`.
pub(super) fn encrypt(keys: &Keys, payload: &[u8]) -> Result<Vec<u8>, Unspecified> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|_| Unspecified)?;
    encrypt_with(keys, payload, &PrivateKey::generate(&ECDH_P256)?, &salt)
}

fn encrypt_with(
    keys: &Keys,
    payload: &[u8],
    sender: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, Unspecified> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Unspecified);
    }
    let sender_public = sender.compute_public_key()?;
    let peer = UnparsedPublicKey::new(&ECDH_P256, &keys.p256dh);
    let ikm = agreement::agree(sender, peer, Unspecified, |shared| {
        let info: [&[u8]; 3] = [b"WebPush: info\0", &keys.p256dh, sender_public.as_ref()];
        derive(&keys.auth, shared, &info, 32)
    })?;
    let key = derive(salt, &ikm, &[b"Content-Encoding: aes128gcm\0"], 16)?;
    let nonce = derive(salt, &ikm, &[b"Content-Encoding: nonce\0"], 12)?;

    let mut record = payload.to_vec();
    // The delimiter of the last record.
    record.push(2);
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key)?)
        .seal_in_place_append_tag(
            aead::Nonce::try_assume_unique_for_key(&nonce)?,
            aead::Aad::empty(),
            &mut record,
        )?;

    let mut out = Vec::with_capacity(16 + 4 + 1 + PUBLIC_KEY + record.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD.to_be_bytes());
    out.push(PUBLIC_KEY as u8);
    out.extend_from_slice(sender_public.as_ref());
    out.extend_from_slice(&record);
    Ok(out)
}

/// The host's VAPID key pair.
pub(super) struct Vapid(EcdsaKeyPair);

impl Vapid {
    /// A new key as PKCS#8, to store.
    pub fn generate() -> Result<Vec<u8>, Unspecified> {
        let doc =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())?;
        Ok(doc.as_ref().to_vec())
    }

    pub fn open(pkcs8: &[u8]) -> Result<Self, Unspecified> {
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8)
            .map(Self)
            .map_err(|_| Unspecified)
    }

    /// The `applicationServerKey` a browser subscribes with.
    pub fn public_key(&self) -> String {
        B64.encode(self.0.public_key())
    }

    /// The `Authorization` header for a push service's origin.
    pub fn authorization(&self, origin: &str, now_secs: u64) -> Result<String, Unspecified> {
        let claims = serde_json::json!({
            "aud": origin,
            "exp": now_secs + JWT_TTL_SECS,
            "sub": VAPID_SUBJECT,
        });
        let signed = format!(
            "{}.{}",
            B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#),
            B64.encode(claims.to_string())
        );
        let sig = self.0.sign(&SystemRandom::new(), signed.as_bytes())?;
        Ok(format!(
            "vapid t={signed}.{}, k={}",
            B64.encode(sig),
            self.public_key()
        ))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A browser's half of a subscription, to read what the host sent.
    pub(crate) struct Browser {
        key: PrivateKey,
        auth: Vec<u8>,
    }

    impl Browser {
        pub fn new() -> Self {
            Self {
                key: PrivateKey::generate(&ECDH_P256).unwrap(),
                auth: vec![7; AUTH],
            }
        }

        pub fn p256dh(&self) -> String {
            B64.encode(self.key.compute_public_key().unwrap())
        }

        pub fn auth(&self) -> String {
            B64.encode(&self.auth)
        }

        pub fn decrypt(&self, body: &[u8]) -> Vec<u8> {
            let (salt, rest) = body.split_at(16);
            let (header, record) = rest.split_at(5 + PUBLIC_KEY);
            assert_eq!(header[..4], RECORD.to_be_bytes());
            assert_eq!(usize::from(header[4]), PUBLIC_KEY);
            let sender = &header[5..];
            let me = self.key.compute_public_key().unwrap();
            let ikm = agreement::agree(
                &self.key,
                UnparsedPublicKey::new(&ECDH_P256, sender),
                Unspecified,
                |shared| {
                    let info: [&[u8]; 3] = [b"WebPush: info\0", me.as_ref(), sender];
                    derive(&self.auth, shared, &info, 32)
                },
            )
            .unwrap();
            let key = derive(salt, &ikm, &[b"Content-Encoding: aes128gcm\0"], 16).unwrap();
            let nonce = derive(salt, &ikm, &[b"Content-Encoding: nonce\0"], 12).unwrap();
            let mut record = record.to_vec();
            let open =
                aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key).unwrap());
            let out = open
                .open_in_place(
                    aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                    aead::Aad::empty(),
                    &mut record,
                )
                .unwrap();
            assert_eq!(out.last(), Some(&2));
            out[..out.len() - 1].to_vec()
        }
    }

    fn b64(s: &str) -> Vec<u8> {
        B64.decode(s).unwrap()
    }

    /// RFC 8291, section 5 and appendix A.
    #[test]
    fn rfc_8291_example() {
        let keys = Keys::parse(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
        )
        .unwrap();
        let sender = PrivateKey::from_private_key(
            &ECDH_P256,
            &b64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"),
        )
        .unwrap();
        let salt: [u8; 16] = b64("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = encrypt_with(
            &keys,
            b"When I grow up, I want to be a watermelon",
            &sender,
            &salt,
        )
        .unwrap();
        assert_eq!(
            B64.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    /// RFC 8292, section 2.4: the example token verifies, and ours has its shape.
    #[test]
    fn rfc_8292_example() {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
        let verify = |token: &str, key: &str| {
            let (signed, sig) = token.rsplit_once('.').unwrap();
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, b64(key))
                .verify(signed.as_bytes(), &b64(sig))
                .is_ok()
        };
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJhdWQiOiJodHRwczovL3B1c2guZXhhbXBsZS5uZXQiLCJleHAiOjE0NTM1MjM3NjgsInN1YiI6Im1haWx0bzpwdXNoQGV4YW1wbGUuY29tIn0.i3CYb7t4xfxCDquptFOepC9GAu_HLGkMlMuCGSK2rpiUfnK9ojFwDXb1JrErtmysazNjjvW2L9OkSSHzvoD1oA";
        let key = "BA1Hxzyi1RUM1b5wjxsn7nGxAszw2u61m164i3MrAIxHF6YK5h4SDYic-dRuU_RCPCfA5aq9ojSwk5Y2EmClBPs";
        assert!(verify(token, key));

        let vapid = Vapid::open(&Vapid::generate().unwrap()).unwrap();
        let header = vapid
            .authorization("https://push.example.net", 1_000)
            .unwrap();
        let (t, k) = header
            .strip_prefix("vapid t=")
            .and_then(|h| h.split_once(", k="))
            .unwrap();
        assert_eq!(k, vapid.public_key());
        assert!(verify(t, k));
        let parts: Vec<_> = t.split('.').collect();
        assert_eq!(parts[0], token.split('.').next().unwrap());
        let claims: serde_json::Value = serde_json::from_slice(&b64(parts[1])).unwrap();
        assert_eq!(
            claims,
            serde_json::json!({
                "aud": "https://push.example.net", "exp": 44_200, "sub": VAPID_SUBJECT,
            })
        );
    }

    #[test]
    fn a_browser_reads_what_was_encrypted() {
        let b = Browser::new();
        let keys = Keys::parse(&b.p256dh(), &b.auth()).unwrap();
        let longest = vec![b'x'; MAX_PAYLOAD];
        let body = encrypt(&keys, &longest).unwrap();
        assert_eq!(b.decrypt(&body), longest);
        assert!(encrypt(&keys, &[0; MAX_PAYLOAD + 1]).is_err());
    }

    #[test]
    fn bad_keys_are_refused() {
        let b = Browser::new();
        assert!(Keys::parse("", "").is_none());
        assert!(Keys::parse(&b.p256dh(), "AAAA").is_none());
        assert!(Keys::parse(&b.p256dh()[..80], &b.auth()).is_none());
        let off_curve = B64.encode([&[4u8][..], &[1; 64]].concat());
        let keys = Keys::parse(&off_curve, &b.auth()).unwrap();
        assert!(encrypt(&keys, b"x").is_err());
    }
}
