//! GitHub in a sandbox (`docs/places.md`, Sandboxes): `gh`, `git` and Recur's own forge calls in
//! the box reach GitHub through the Manager's proxy, which signs them with this machine's `gh`
//! login, when its network reaches GitHub. The box holds a stand-in only.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use recur_agent::{Credential, ModelLogin, Route, StandIn};
use recur_forge::Gh;
use recur_services::api::{SandboxNetwork, SandboxProfile};

/// Everything a `gh` or `git` on this machine may do there.
const ROUTES: &[Route] = &[
    Route::lent("*", "github.com", "/*"),
    Route::lent("*", "api.github.com", "/*"),
    Route::lent("*", "uploads.github.com", "/*"),
];

/// The token of a box's `gh`.
const STAND_IN: &str = "gho_standinrecur000000000000000000000000";
const HOSTS: &str = "github.com";
const TTL: Duration = Duration::from_secs(30);
const READ: Duration = Duration::from_secs(10);
const NOT_SIGNED_IN: &str =
    "gh is not signed in on the machine that runs this sandbox: run `gh auth login` there.";

/// This machine's, shared by every engine of the process.
static GITHUB: LazyLock<Arc<dyn ModelLogin>> = LazyLock::new(|| Arc::new(GitHubLogin::default()));

/// What a sandbox's requests are signed with: `engine`'s model logins, GitHub's when `github`,
/// and git's commit signing.
pub(crate) fn proxy_logins(
    engine: &recur_engine::Engine,
    github: bool,
) -> Vec<Arc<dyn ModelLogin>> {
    let mut all = engine.model_logins();
    if github {
        all.push(Arc::clone(&GITHUB));
    }
    all.push(Arc::new(crate::git_signing::SigningLogin));
    all
}

/// A box whose network leaves GitHub out is not lent this machine's login either.
pub(crate) fn lends_github(p: &SandboxProfile) -> bool {
    let named = |d: &String| ["github.com", "api.github.com", "*.github.com"].contains(&d.as_str());
    match p.network {
        SandboxNetwork::Open | SandboxNetwork::Default => true,
        SandboxNetwork::Only => p.domains.iter().any(named),
    }
}

#[derive(Default)]
struct GitHubLogin {
    gh: Gh,
    token: Mutex<Option<(String, Instant)>>,
}

impl GitHubLogin {
    /// `gh auth token`, read again after [`TTL`] or when GitHub refused it.
    async fn token(&self, stale: bool) -> Result<String, String> {
        if let Some((t, at)) = self.token.lock().clone()
            && !stale
            && at.elapsed() < TTL
        {
            return Ok(t);
        }
        let read = self.gh.stdout(
            std::path::Path::new(""),
            &["auth", "token", "--hostname", HOSTS],
        );
        let out = tokio::time::timeout(READ, read).await;
        let t = match out {
            Ok(Ok(t)) if !t.trim().is_empty() => t.trim().to_owned(),
            _ => return Err(NOT_SIGNED_IN.into()),
        };
        *self.token.lock() = Some((t.clone(), Instant::now()));
        Ok(t)
    }
}

/// Git sends a password, the API a bearer.
fn sign(host: &str, token: &str) -> String {
    match host {
        "github.com" => {
            let pair = format!("x-access-token:{token}");
            let b64 = base64::engine::general_purpose::STANDARD.encode(pair);
            format!("Basic {b64}")
        }
        _ => format!("Bearer {token}"),
    }
}

#[async_trait::async_trait]
impl ModelLogin for GitHubLogin {
    fn provider(&self) -> &str {
        "github"
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, route: &Route, stale: bool) -> Result<Credential, String> {
        let token = self.token(stale).await?;
        Ok(Credential {
            headers: vec![("authorization".into(), sign(&route.host, &token))],
            stand_in: STAND_IN.into(),
        })
    }

    /// `gh` in the box is signed in, with nothing secret.
    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        self.token(false).await?;
        let hosts = format!(
            "{HOSTS}:\n    users:\n        recur:\n            oauth_token: {STAND_IN}\n    git_protocol: https\n    oauth_token: {STAND_IN}\n    user: recur\n"
        );
        Ok(vec![StandIn {
            path: ".config/gh/hosts.yml".into(),
            content: hosts.into_bytes(),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_gets_a_password_and_the_api_a_bearer() {
        let basic = sign("github.com", "t0k");
        let b64 = basic.strip_prefix("Basic ").unwrap();
        let pair = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(pair, b"x-access-token:t0k");
        assert_eq!(sign("api.github.com", "t0k"), "Bearer t0k");
        let lent = &ROUTES[0];
        assert!(lent.takes("POST", "github.com", "/o/r.git/git-receive-pack"));
        assert!(lent.takes("GET", "github.com", "/o/r.git/info/refs"));
    }

    #[test]
    fn only_a_network_that_reaches_github_is_lent_it() {
        let only = |domains: &[&str]| SandboxProfile {
            network: SandboxNetwork::Only,
            domains: domains.iter().map(|d| (*d).to_owned()).collect(),
            ..Default::default()
        };
        assert!(lends_github(&SandboxProfile::default()));
        assert!(lends_github(&only(&["api.github.com"])));
        assert!(!lends_github(&only(&[])));
        assert!(!lends_github(&only(&[
            "registry.npmjs.org",
            "githubusercontent.com"
        ])));
    }
}
