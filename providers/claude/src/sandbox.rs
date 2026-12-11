//! Claude Code in a sandbox (`docs/places.md`, Sandboxes): the box signs in with a stand-in, and
//! the Manager's model proxy signs its requests with this machine's own Claude Code login, read
//! from Claude Code's store each time and refreshed by Claude Code itself (`claude auth status`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use recur_agent::{Credential, ModelLogin, Route, StandIn};
use recur_domain::PROVIDER_CLAUDE_CODE;
use serde_json::{Value, json};

/// Its model requests; profile, flags, connectors, telemetry and the OAuth refresh are refused.
const ROUTES: &[Route] = &[Route::signed("POST", "api.anthropic.com", "/v1/messages")];

/// The bearer of a box's stand-in login.
pub const STAND_IN: &str = "sk-ant-oat01-standin-recur-0000000000000000000000000000000000000000";
/// 2100, in ms: a stand-in Claude Code never tries to refresh.
const NEVER_MS: i64 = 4_102_444_800_000;
/// Claude Code refreshes a login with less than this left.
const MARGIN_MS: i64 = 5 * 60 * 1000;
const READ: Duration = Duration::from_secs(10);
const REFRESH: Duration = Duration::from_secs(60);
const NOT_SIGNED_IN: &str =
    "Claude Code is not signed in there: run `claude` and sign in with /login.";

pub(crate) struct ClaudeLogin {
    pub bin: String,
    /// One `claude auth status` at a time.
    pub refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl ClaudeLogin {
    /// Claude Code's `claudeAiOauth`.
    async fn read(&self) -> Result<Value, String> {
        let raw = match cfg!(target_os = "macos") {
            true => keychain().await?,
            false => tokio::fs::read(credentials_file()).await.ok(),
        };
        let all: Value = raw
            .and_then(|r| serde_json::from_slice(&r).ok())
            .ok_or_else(|| NOT_SIGNED_IN.to_owned())?;
        let oauth = all["claudeAiOauth"].clone();
        match oauth["accessToken"].as_str() {
            Some(t) if !t.is_empty() => Ok(oauth),
            _ => Err(NOT_SIGNED_IN.into()),
        }
    }

    /// Claude Code refreshes its own login (its lock, its store) when it runs with little left.
    async fn refresh(&self) {
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.args(["auth", "status"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(REFRESH, cmd.status()).await {
            Ok(Ok(s)) if s.success() => {}
            Ok(Ok(s)) => tracing::warn!("claude: `claude auth status` for a sandbox: {s}"),
            Ok(Err(e)) => tracing::warn!("claude: `claude auth status` for a sandbox: {e}"),
            Err(_) => tracing::warn!("claude: `claude auth status` for a sandbox took too long"),
        }
    }
}

/// `~/.claude/.credentials.json`, where Claude Code keeps its login off macOS.
fn credentials_file() -> PathBuf {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) => PathBuf::from(d),
        None => std::env::home_dir().unwrap_or_default().join(".claude"),
    };
    dir.join(".credentials.json")
}

/// The keychain item Claude Code keeps its login in on macOS; `None` without one.
async fn keychain() -> Result<Option<Vec<u8>>, String> {
    let mut cmd = tokio::process::Command::new("/usr/bin/security");
    cmd.args([
        "find-generic-password",
        "-s",
        "Claude Code-credentials",
        "-w",
    ])
    .stdin(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    match tokio::time::timeout(READ, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(Some(out.stdout)),
        Ok(Ok(_)) => Ok(None),
        Ok(Err(e)) => Err(format!(
            "Reading Claude Code's login from the keychain: {e}"
        )),
        Err(_) => Err("Reading Claude Code's login from the keychain took too long.".into()),
    }
}

#[async_trait::async_trait]
impl ModelLogin for ClaudeLogin {
    fn provider(&self) -> &str {
        PROVIDER_CLAUDE_CODE
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, stale: bool) -> Result<Credential, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let mut oauth = self.read().await?;
        let ends = oauth["expiresAt"].as_i64().unwrap_or(i64::MAX);
        if stale || ends < now + MARGIN_MS {
            let _one = self.refreshing.lock().await;
            let again = self.read().await?;
            if again["accessToken"] == oauth["accessToken"] {
                self.refresh().await;
                oauth = self.read().await?;
            } else {
                oauth = again;
            }
        }
        let token = oauth["accessToken"].as_str().unwrap_or_default();
        Ok(Credential {
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            stand_in: STAND_IN.into(),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        let real = self.read().await?;
        Ok(vec![StandIn {
            path: ".claude/.credentials.json".into(),
            content: stand_in(&real).to_string().into_bytes(),
        }])
    }
}

/// A login of the same shape, plan and limits as `real`, with nothing secret in it.
fn stand_in(real: &Value) -> Value {
    json!({"claudeAiOauth": {
        "accessToken": STAND_IN,
        "refreshToken": "sk-ant-ort01-standin-recur",
        "expiresAt": NEVER_MS,
        "scopes": real["scopes"],
        "subscriptionType": real["subscriptionType"],
        "rateLimitTier": real["rateLimitTier"],
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stand_in_keeps_the_plan_and_none_of_the_secrets() {
        let real = json!({
            "accessToken": "sk-ant-oat01-real", "refreshToken": "sk-ant-ort01-real",
            "expiresAt": 1, "scopes": ["user:inference"], "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_20x",
        });
        let s = stand_in(&real);
        let text = s.to_string();
        assert!(!text.contains("-real"), "{text}");
        assert_eq!(s["claudeAiOauth"]["accessToken"], STAND_IN);
        assert_eq!(s["claudeAiOauth"]["expiresAt"], NEVER_MS);
        assert_eq!(s["claudeAiOauth"]["subscriptionType"], "max");
        assert_eq!(
            s["claudeAiOauth"]["rateLimitTier"],
            "default_claude_max_20x"
        );
        assert_eq!(s["claudeAiOauth"]["scopes"], json!(["user:inference"]));
    }
}
