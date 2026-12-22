//! Codex in a sandbox (`docs/places.md`, Sandboxes): the box signs in with an unsigned stand-in
//! of this machine's ChatGPT login, and the Manager's model proxy signs its requests with the
//! login in Recur's `CODEX_HOME`, which a throwaway app-server refreshes (`account/read`).

use std::path::PathBuf;
use std::sync::Arc;

use recur_agent::login::{jwt_claims, unsigned_jwt};
use recur_agent::{Credential, ModelLogin, Route, StandIn};
use recur_domain::{PROVIDER_CODEX, Settings};
use serde_json::{Value, json};

use crate::server::seed_auth;
use crate::status::{ProbeEnv, refresh};

const HOST: &str = "chatgpt.com";

/// What Codex needs of ChatGPT for a turn; analytics, plugins and settings are refused.
const ROUTES: &[Route] = &[
    Route::signed("POST", HOST, "/backend-api/codex/responses"),
    // Its WebSocket.
    Route::signed("GET", HOST, "/backend-api/codex/responses"),
    Route::signed("GET", HOST, "/backend-api/wham/accounts/check"),
    Route::signed("GET", HOST, "/backend-api/codex/models"),
];

/// The year 2100: a stand-in Codex never tries to refresh.
const NEVER: i64 = 4_102_444_800;
/// A login that expires sooner is refreshed first.
const MARGIN: i64 = 300;
const NOT_SIGNED_IN: &str = "Codex is not signed in there: sign in with ChatGPT under Settings → Providers → Codex, or run `codex login`.";

pub(crate) struct CodexLogin {
    pub env: ProbeEnv,
    pub bin: Result<String, String>,
    pub chatgpt: bool,
    /// One refresh at a time.
    pub refreshing: Arc<tokio::sync::Mutex<()>>,
}

/// Of `auth.json`: the tokens, and the account and plan.
struct Tokens {
    access: String,
    account: String,
    plan: String,
    expires: i64,
}

impl CodexLogin {
    fn auth_file(&self) -> PathBuf {
        self.env.home.join("auth.json")
    }

    fn read(&self) -> Result<Tokens, String> {
        if !self.chatgpt {
            return Err(
                "Codex there uses an API key; a sandbox needs its ChatGPT login: turn on ChatGPT sign-in under Settings → Providers → Codex."
                    .into(),
            );
        }
        if let Some(from) = &self.env.seed_auth_from {
            let _ = seed_auth(from, &self.auth_file());
        }
        let raw = std::fs::read(self.auth_file()).map_err(|_| NOT_SIGNED_IN.to_owned())?;
        let auth: Value = serde_json::from_slice(&raw).map_err(|_| NOT_SIGNED_IN.to_owned())?;
        let t = &auth["tokens"];
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let (access, account) = (text(&t["access_token"]), text(&t["account_id"]));
        if access.is_empty() || account.is_empty() {
            return Err(NOT_SIGNED_IN.into());
        }
        let id = jwt_claims(t["id_token"].as_str().unwrap_or_default()).unwrap_or_default();
        let expires = jwt_claims(&access).and_then(|c| c["exp"].as_i64());
        Ok(Tokens {
            plan: text(&id["https://api.openai.com/auth"]["chatgpt_plan_type"]),
            access,
            account,
            expires: expires.unwrap_or(i64::MAX),
        })
    }

    async fn refresh(&self) -> Result<(), String> {
        let bin = self.bin.clone()?;
        refresh(&self.env, &bin).await
    }
}

#[async_trait::async_trait]
impl ModelLogin for CodexLogin {
    fn provider(&self) -> &str {
        PROVIDER_CODEX
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, stale: bool) -> Result<Credential, String> {
        let now = chrono::Utc::now().timestamp();
        let mut t = self.read()?;
        if stale || t.expires < now + MARGIN {
            let _one = self.refreshing.lock().await;
            let again = self.read()?;
            if again.access == t.access {
                // An access token that still works is used when the refresh fails.
                if let Err(e) = self.refresh().await {
                    tracing::warn!("codex: refreshing the login for a sandbox: {e}");
                }
                t = self.read()?;
            } else {
                t = again;
            }
        }
        Ok(Credential {
            headers: vec![
                ("authorization".into(), format!("Bearer {}", t.access)),
                ("chatgpt-account-id".into(), t.account.clone()),
            ],
            stand_in: stand_in_tokens(&t.account, &t.plan).1,
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        let t = self.read()?;
        let (id, access) = stand_in_tokens(&t.account, &t.plan);
        let auth = json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": id,
                "access_token": access,
                "refresh_token": "rt_standin",
                "account_id": t.account,
            },
            "last_refresh": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        });
        Ok(vec![StandIn {
            path: ".codex/auth.json".into(),
            content: auth.to_string().into_bytes(),
        }])
    }

    fn sign_in(&self, box_settings: &mut Settings) {
        box_settings.codex_chat_gpt_auth = true;
    }
}

/// The stand-in id and access tokens: unsigned, with the account and plan (identifiers, which
/// routing needs) and nothing of the person's.
fn stand_in_tokens(account: &str, plan: &str) -> (String, String) {
    let auth = json!({
        "user_id": "user-standin",
        "chatgpt_account_id": account,
        "chatgpt_user_id": "user-standin",
        "chatgpt_plan_type": plan,
        "chatgpt_account_user_id": format!("user-standin__{account}"),
    });
    let mut id_auth = auth.clone();
    id_auth["groups"] = json!([]);
    id_auth["organizations"] = json!([]);
    id_auth["chatgpt_subscription_active_until"] = json!("2099-01-01T00:00:00+00:00");
    let id = json!({
        "https://api.openai.com/auth": id_auth,
        "email": "standin@example.invalid",
        "email_verified": true,
        "sub": "standin",
        "iss": "https://auth.openai.com",
        "aud": ["app_standin"],
        "iat": 0,
        "exp": NEVER,
        "auth_time": 0,
    });
    let access = json!({
        "https://api.openai.com/auth": auth,
        "https://api.openai.com/profile": {"email": "standin@example.invalid", "email_verified": true},
        "sub": "standin",
        "iss": "https://auth.openai.com",
        "aud": ["https://api.openai.com/v1"],
        "client_id": "app_standin",
        "scp": ["openid", "profile", "email", "offline_access"],
        "iat": 0,
        "nbf": 0,
        "exp": NEVER,
    });
    (unsigned_jwt(&id), unsigned_jwt(&access))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(dir: &std::path::Path, auth: Option<Value>) -> CodexLogin {
        if let Some(a) = auth {
            std::fs::write(dir.join("auth.json"), a.to_string()).unwrap();
        }
        CodexLogin {
            env: ProbeEnv {
                home: dir.to_owned(),
                data_dir: dir.to_owned(),
                env_scrub: Vec::new(),
                seed_auth_from: None,
            },
            bin: Err("no codex here".into()),
            chatgpt: true,
            refreshing: Arc::default(),
        }
    }

    #[tokio::test]
    async fn the_box_gets_a_stand_in_and_the_proxy_the_real_token() {
        let dir = tempfile::tempdir().unwrap();
        let claims = json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "pro"}});
        let real_id = unsigned_jwt(&claims);
        let real_access = unsigned_jwt(&json!({"exp": NEVER}));
        let l = login(
            dir.path(),
            Some(json!({"tokens": {
                "id_token": real_id, "access_token": real_access,
                "refresh_token": "rt_real", "account_id": "acct-1",
            }})),
        );
        let c = l.credential(&ROUTES[0], false).await.unwrap();
        assert_eq!(c.headers[0].1, format!("Bearer {real_access}"));
        assert_eq!(c.headers[1], ("chatgpt-account-id".into(), "acct-1".into()));
        let files = l.stand_ins().await.unwrap();
        let text = String::from_utf8(files[0].content.clone()).unwrap();
        assert!(!text.contains(&real_access) && !text.contains("rt_real"));
        let auth: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(auth["tokens"]["access_token"], c.stand_in.as_str());
        assert_eq!(auth["tokens"]["account_id"], "acct-1");
        let id = jwt_claims(auth["tokens"]["id_token"].as_str().unwrap()).unwrap();
        assert_eq!(
            id["https://api.openai.com/auth"]["chatgpt_plan_type"],
            "pro"
        );
        assert_eq!(id["exp"], NEVER);
    }

    #[tokio::test]
    async fn no_login_says_what_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = login(dir.path(), None)
            .credential(&ROUTES[0], false)
            .await
            .unwrap_err();
        assert!(e.contains("codex login"), "{e}");
    }
}
