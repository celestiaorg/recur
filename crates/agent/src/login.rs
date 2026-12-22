//! A provider's subscription login as a sandbox uses it (`docs/places.md`, Sandboxes): its CLI
//! runs in the box with stand-in credentials, and the Manager's model proxy forwards the requests
//! [`ModelLogin::routes`] admits with the real ones, which never leave the Manager.

use std::borrow::Cow;

use recur_domain::Settings;

/// A request the proxy takes: exactly this method (any for `*`) and host, and this path (the
/// query aside), or any path below it when it ends in `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: &'static str,
    pub host: Cow<'static, str>,
    pub path: Cow<'static, str>,
    pub via: Via,
}

/// What the proxy does with a request of a [`Route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// Forwarded with the box's stand-in swapped for the credential.
    Signed,
    /// Forwarded with no credential at all: it is public.
    Open,
    /// Forwarded signed, stand-in or not: everything in the box may use it. Without a
    /// credential here it goes as it is.
    Lent,
    /// Answered by the proxy with this JSON, once the stand-in is checked; never forwarded.
    Answer(&'static str),
    /// Answered by the login on this machine ([`ModelLogin::serve`]) from the whole body; never
    /// forwarded.
    Served,
}

impl Route {
    const fn new(method: &'static str, host: &'static str, path: &'static str, via: Via) -> Self {
        Self {
            method,
            host: Cow::Borrowed(host),
            path: Cow::Borrowed(path),
            via,
        }
    }

    pub const fn signed(method: &'static str, host: &'static str, path: &'static str) -> Self {
        Self::new(method, host, path, Via::Signed)
    }

    pub const fn open(method: &'static str, host: &'static str, path: &'static str) -> Self {
        Self::new(method, host, path, Via::Open)
    }

    pub const fn lent(method: &'static str, host: &'static str, path: &'static str) -> Self {
        Self::new(method, host, path, Via::Lent)
    }

    pub const fn served(method: &'static str, host: &'static str, path: &'static str) -> Self {
        Self::new(method, host, path, Via::Served)
    }

    pub const fn answer(
        method: &'static str,
        host: &'static str,
        path: &'static str,
        json: &'static str,
    ) -> Self {
        Self::new(method, host, path, Via::Answer(json))
    }

    pub fn takes(&self, method: &str, host: &str, path: &str) -> bool {
        let path_fits = match self.path.strip_suffix('*') {
            Some(prefix) => path.starts_with(prefix),
            None => self.path == path,
        };
        (self.method == "*" || self.method == method) && self.host == host && path_fits
    }
}

/// What signs a forwarded request now.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    /// Set on the request in place of what the box sent, `Authorization` among them.
    pub headers: Vec<(String, String)>,
    /// The bearer the box's stand-in sends; anything else is refused.
    pub stand_in: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.headers.iter().map(|(k, _)| k).collect();
        f.debug_struct("Credential")
            .field("headers", &names)
            .finish_non_exhaustive()
    }
}

/// A file of a box's home that signs its CLI in with stand-ins: no secret in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandIn {
    /// Below the home.
    pub path: String,
    pub content: Vec<u8>,
}

#[async_trait::async_trait]
pub trait ModelLogin: Send + Sync {
    /// The provider's id.
    fn provider(&self) -> &str;
    /// What may reach the model's hosts; everything else is refused.
    fn routes(&self) -> Vec<Route>;
    /// What signs a request of `route` on this machine, read from the login's own store each
    /// time it is asked for. `stale`: the host refused it, so it is refreshed first. An error is
    /// a sentence that says what to run on this machine.
    async fn credential(&self, route: &Route, stale: bool) -> Result<Credential, String>;
    /// The stand-ins a box's home gets, made from this machine's login.
    async fn stand_ins(&self) -> Result<Vec<StandIn>, String>;
    /// Signs a box's settings in with stand-ins of this machine's login.
    fn sign_in(&self, _box_settings: &mut Settings) {}
    /// The answer to a request of a [`Via::Served`] route with this body; an error is a sentence
    /// for the box.
    async fn serve(&self, _route: &Route, _body: &[u8]) -> Result<Vec<u8>, String> {
        Err("Nothing here answers this.".into())
    }
}

/// The regular files below `dir`, symlinks left out.
pub fn files_below(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(e.path()),
                Ok(t) if t.is_file() => out.push(e.path()),
                _ => {}
            }
        }
    }
    out
}

/// An unsigned JWT of `claims`: what a CLI reads of a token it does not verify. Its signature is
/// a placeholder, since a parser may want three parts that are not empty.
pub fn unsigned_jwt(claims: &serde_json::Value) -> String {
    use base64::Engine as _;
    let b64 = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.{}",
        b64(br#"{"alg":"none","typ":"JWT"}"#),
        b64(claims.to_string().as_bytes()),
        b64(b"standin"),
    )
}

/// The claims of a JWT, unverified.
pub fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let body = token.split('.').nth(1)?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jwt_reads_back_and_a_credential_does_not_print() {
        let claims = serde_json::json!({"sub": "standin", "exp": 4102444800u64});
        assert_eq!(jwt_claims(&unsigned_jwt(&claims)), Some(claims));
        let c = Credential {
            headers: vec![("authorization".into(), "Bearer real-secret".into())],
            stand_in: "s".into(),
        };
        assert!(!format!("{c:?}").contains("real-secret"));
    }

    #[test]
    fn a_route_takes_its_path_or_what_is_below_a_star() {
        let exact = Route::signed("POST", "h", "/v1/messages");
        assert!(exact.takes("POST", "h", "/v1/messages"));
        assert!(!exact.takes("POST", "h", "/v1/messages/x"));
        assert!(!exact.takes("GET", "h", "/v1/messages"));
        assert!(!exact.takes("POST", "g", "/v1/messages"));
        let below = Route::open("POST", "h", "/zen/v1/*");
        assert!(below.takes("POST", "h", "/zen/v1/responses"));
        assert!(!below.takes("POST", "h", "/zen/v2/responses"));
    }
}
