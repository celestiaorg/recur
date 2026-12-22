//! ChatGPT in a sandbox (`docs/places.md`, Sandboxes): the box's engine runs Recur's loop itself,
//! signed in with a stand-in of this machine's ChatGPT login, and its requests go through the
//! Manager's model proxy, which signs them with the login in Recur's own store here (refreshed
//! as any turn here refreshes it).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use recur_agent::{Credential, ModelLogin, Route, StandIn};
use recur_domain::{PROVIDER_CHATGPT, Settings};

use crate::auth::{Account, Auth, AuthFile, Credentials, OAUTH_CLIENT_ID};

const HOST: &str = "chatgpt.com";
const ROUTES: &[Route] = &[
    Route::signed("POST", HOST, "/backend-api/codex/responses"),
    Route::signed("GET", HOST, "/backend-api/codex/models"),
];
/// The bearer of a box's stand-in login.
pub const STAND_IN: &str = "recur-standin-chatgpt";
/// Where a box's engine keeps its ChatGPT login: `chatgpt-auth.json` of its data folder.
const BOX_AUTH: &str = ".config/Recur/chatgpt-auth.json";

pub(crate) struct ChatGptLogin {
    pub auth: Arc<Auth>,
    /// This machine's settings: the account turns run as, and its models.
    pub settings: Settings,
}

impl ChatGptLogin {
    fn account(&self) -> &str {
        &self.settings.chat_gpt_account_id
    }
}

#[async_trait::async_trait]
impl ModelLogin for ChatGptLogin {
    fn provider(&self) -> &str {
        PROVIDER_CHATGPT
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, _stale: bool) -> Result<Credential, String> {
        let st = self.auth.state.lock().await;
        let a = self.auth.access_credentials(&st, self.account()).await?;
        Ok(Credential {
            headers: vec![
                ("authorization".into(), format!("Bearer {}", a.access_token)),
                ("chatgpt-account-id".into(), a.workspace_id),
            ],
            stand_in: STAND_IN.into(),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        let mut all = self.auth.read()?;
        let account = self.account().to_owned();
        let a = all.account(&account).filter(|a| {
            !account.is_empty() && a.client_id == OAUTH_CLIENT_ID && !a.access_token.is_empty()
        });
        let Some(a) = a else {
            return Err(
                "ChatGPT is not signed in there: sign in under Settings → Providers → OpenAI."
                    .into(),
            );
        };
        let stand_in = AuthFile {
            active: account.clone(),
            accounts: vec![Credentials {
                account: Account {
                    id: account,
                    email: "standin@example.invalid".into(),
                },
                subject: "standin".into(),
                client_id: OAUTH_CLIENT_ID.into(),
                workspace_id: a.workspace_id.clone(),
                access_token: STAND_IN.into(),
                refresh_token: "rt_standin".into(),
                expires_at: DateTime::<Utc>::from_timestamp(4_102_444_800, 0).unwrap_or_default(),
                ..Default::default()
            }],
        };
        Ok(vec![StandIn {
            path: BOX_AUTH.into(),
            content: serde_json::to_vec(&stand_in).map_err(|e| e.to_string())?,
        }])
    }

    fn sign_in(&self, box_settings: &mut Settings) {
        if self.settings.chatgpt_configured() {
            box_settings.chat_gpt_account_id = self.settings.chat_gpt_account_id.clone();
            box_settings.chat_gpt_models = self.settings.chat_gpt_models.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use recur_domain::CompatibleModel;

    use super::*;

    #[tokio::test]
    async fn a_box_gets_a_stand_in_that_never_expires_and_the_proxy_the_real_token() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(Auth::new(dir.path().to_owned()));
        let real = AuthFile {
            active: "acct".into(),
            accounts: vec![Credentials {
                account: Account {
                    id: "acct".into(),
                    email: "me@example.com".into(),
                },
                subject: "me".into(),
                client_id: OAUTH_CLIENT_ID.into(),
                workspace_id: "ws-1".into(),
                access_token: "at-real".into(),
                refresh_token: "rt-real".into(),
                expires_at: Utc::now() + chrono::Duration::hours(1),
                ..Default::default()
            }],
        };
        auth.write(&real).unwrap();
        let settings = Settings {
            chat_gpt_account_id: "acct".into(),
            chat_gpt_models: vec![CompatibleModel {
                id: "gpt-6-luna".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let l = ChatGptLogin { auth, settings };
        let c = l.credential(&ROUTES[0], false).await.unwrap();
        assert_eq!(c.stand_in, STAND_IN);
        assert_eq!(
            c.headers,
            [
                ("authorization".to_owned(), "Bearer at-real".to_owned()),
                ("chatgpt-account-id".to_owned(), "ws-1".to_owned()),
            ]
        );
        let files = l.stand_ins().await.unwrap();
        assert_eq!(files[0].path, BOX_AUTH);
        let text = String::from_utf8(files[0].content.clone()).unwrap();
        assert!(!text.contains("real") && !text.contains("me@"), "{text}");
        let boxed: AuthFile = serde_json::from_str(&text).unwrap();
        assert_eq!(boxed.active, "acct");
        assert_eq!(boxed.accounts[0].workspace_id, "ws-1");
        assert_eq!(boxed.accounts[0].expires_at.timestamp(), 4_102_444_800);
        let mut set = Settings::default();
        l.sign_in(&mut set);
        assert_eq!(set.chat_gpt_account_id, "acct");
        assert_eq!(set.chat_gpt_models.len(), 1);
    }

    #[tokio::test]
    async fn without_a_login_nothing_is_signed() {
        let dir = tempfile::tempdir().unwrap();
        let l = ChatGptLogin {
            auth: Arc::new(Auth::new(dir.path().to_owned())),
            settings: Settings::default(),
        };
        assert!(l.credential(&ROUTES[0], false).await.is_err());
        assert!(l.stand_ins().await.is_err());
        let mut set = Settings::default();
        l.sign_in(&mut set);
        assert!(set.chat_gpt_account_id.is_empty());
    }
}
