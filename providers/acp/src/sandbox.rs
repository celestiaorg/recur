//! OpenCode and Antigravity in a sandbox (`docs/places.md`, Sandboxes): each CLI in the box is
//! signed in with stand-ins, and the Manager's model proxy signs its requests with this
//! machine's own login.
//!
//! OpenCode's ChatGPT sign-in is this machine's Codex login (the same OAuth client): its box
//! gets the Codex stand-in, which the proxy signs as it signs Codex's. OpenCode Zen is signed with
//! the key in this machine's OpenCode `auth.json`. Antigravity's login is read from its own store
//! each time and refreshed by Antigravity itself (`agy models`), never by the proxy.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use recur_agent::{Credential, ModelLogin, Route, StandIn};
use recur_domain::{PROVIDER_ANTIGRAVITY, PROVIDER_OPENCODE};
use serde_json::{Value, json};

/// This machine's ChatGPT login as Codex has it, which OpenCode's sign-in in a box stands in for.
pub type ChatGptLogin = Arc<dyn Fn() -> Option<Arc<dyn ModelLogin>> + Send + Sync>;

/// 2100, in ms and as a date: a stand-in that never expires is never refreshed.
const NEVER_MS: i64 = 4_102_444_800_000;
const NEVER: &str = "2100-01-01T00:00:00Z";
const READ: Duration = Duration::from_secs(10);
const REFRESH: Duration = Duration::from_secs(60);

// ---- OpenCode ----

const ZEN: &str = "opencode.ai";
/// The key of a box's OpenCode Zen sign-in.
pub const ZEN_STAND_IN: &str = "sk-recur-standin-opencode";
/// OpenCode's ChatGPT requests, as Codex's login takes them.
const CHATGPT: Route = Route::signed("POST", "chatgpt.com", "/backend-api/codex/responses");
const OPENCODE_ROUTES: &[Route] = &[
    Route::signed("POST", ZEN, "/zen/v1/*"),
    Route::signed("POST", ZEN, "/zen/go/v1/*"),
    Route::signed("POST", ZEN, "/inference/*"),
    // The public catalog, without which a box uses stale endpoints.
    Route::open("GET", "models.opencode.ai", "/api.json"),
];

pub(crate) struct OpenCodeLogin {
    pub chatgpt: Option<ChatGptLogin>,
    /// OpenCode's `auth.json`.
    pub auth: PathBuf,
}

/// Where OpenCode keeps its logins.
pub(crate) fn opencode_auth() -> PathBuf {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(d) => PathBuf::from(d),
        None => std::env::home_dir()
            .unwrap_or_default()
            .join(".local/share"),
    };
    data.join("opencode/auth.json")
}

impl OpenCodeLogin {
    /// The Zen key of this machine's OpenCode.
    fn zen_key(&self) -> Option<String> {
        let raw = std::fs::read(&self.auth).ok()?;
        let all: Value = serde_json::from_slice(&raw).ok()?;
        let zen = &all["opencode"];
        let key = zen["key"].as_str().filter(|_| zen["type"] == "api")?;
        (!key.is_empty()).then(|| key.to_owned())
    }
}

#[async_trait::async_trait]
impl ModelLogin for OpenCodeLogin {
    fn provider(&self) -> &str {
        PROVIDER_OPENCODE
    }

    fn routes(&self) -> Vec<Route> {
        OPENCODE_ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, _stale: bool) -> Result<Credential, String> {
        let key = self.zen_key().ok_or(
            "OpenCode Zen is not signed in there: run `opencode auth login` and pick OpenCode Zen.",
        )?;
        Ok(Credential {
            headers: vec![("authorization".into(), format!("Bearer {key}"))],
            stand_in: ZEN_STAND_IN.into(),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        let mut auth = serde_json::Map::new();
        if self.zen_key().is_some() {
            auth.insert(
                "opencode".into(),
                json!({"type": "api", "key": ZEN_STAND_IN}),
            );
        }
        if let Some(codex) = self.chatgpt.as_ref().and_then(|l| l())
            && let Ok(c) = codex.credential(&CHATGPT, false).await
        {
            let account = c.headers.iter().find(|(k, _)| k == "chatgpt-account-id");
            auth.insert(
                "openai".into(),
                json!({
                    "type": "oauth",
                    "access": c.stand_in,
                    "refresh": "rt_standin",
                    "expires": NEVER_MS,
                    "accountId": account.map(|(_, v)| v.as_str()).unwrap_or_default(),
                }),
            );
        }
        if auth.is_empty() {
            return Err(
                "OpenCode is not signed in there: sign Codex in with ChatGPT, or run `opencode auth login` for OpenCode Zen."
                    .into(),
            );
        }
        Ok(vec![StandIn {
            path: ".local/share/opencode/auth.json".into(),
            content: Value::Object(auth).to_string().into_bytes(),
        }])
    }
}

// ---- Antigravity ----

const CLOUDCODE: &str = "daily-cloudcode-pa.googleapis.com";
/// The bearer of a box's stand-in login.
pub const AGY_STAND_IN: &str = "ya29.standin-recur";
/// What a turn needs; quota, analytics, logging, config and the token refresh are refused.
/// `listExperiments` has the flags without which agy offers the model no MCP tool. `userinfo` is
/// answered here, so the person's email and picture stay out of the box.
const AGY_ROUTES: &[Route] = &[
    Route::signed("POST", CLOUDCODE, "/v1internal:loadCodeAssist"),
    Route::signed("POST", CLOUDCODE, "/v1internal:streamGenerateContent"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchAvailableModels"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchUserInfo"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchAdminControls"),
    Route::signed("POST", CLOUDCODE, "/v1internal:listExperiments"),
    Route::answer(
        "GET",
        "www.googleapis.com",
        "/oauth2/v2/userinfo",
        r#"{"id":"100000000000000000000","email":"standin@example.com","verified_email":true,"name":"Stand-in","picture":""}"#,
    ),
];
/// Antigravity refreshes a login with less than this left.
const AGY_MARGIN: i64 = 300;
const AGY_NOT_SIGNED_IN: &str =
    "Antigravity is not signed in there: run `agy` and sign in with Google.";
/// Where Antigravity keeps its login in a file (Linux without a keyring), below its folder.
const AGY_TOKEN: &str = "antigravity-cli/antigravity-oauth-token";

/// Antigravity's two login slots, the one in use first: since 1.6 a sign-in goes to the
/// `-unified` slot (keychain account `antigravity-unified`, or the token file's name with
/// `-unified`), in use while its session flag is in the folder `dir`.
fn agy_slots(dir: &Path) -> [&'static str; 2] {
    let flags = [
        "antigravity-unified-session".to_owned(),
        format!("{AGY_TOKEN}-unified-session"),
    ];
    match flags.iter().any(|f| dir.join(f).exists()) {
        true => ["-unified", ""],
        false => ["", "-unified"],
    }
}

pub(crate) struct AntigravityLogin {
    pub bin: Result<PathBuf, String>,
    /// Recur's gemini folder for Antigravity (`--gemini-dir`).
    pub home: PathBuf,
    /// One `agy models` at a time.
    pub refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl AntigravityLogin {
    /// Antigravity's login: `{"token": {"access_token", "expiry", …}, …}`.
    async fn read(&self) -> Result<Value, String> {
        let default = std::env::home_dir().unwrap_or_default().join(".gemini");
        let raw = match cfg!(target_os = "macos") {
            true => {
                let mut raw = None;
                for slot in agy_slots(&default) {
                    raw = keychain(&format!("antigravity{slot}")).await?;
                    if raw.is_some() {
                        break;
                    }
                }
                raw
            }
            false => [&self.home, &default].into_iter().find_map(|dir| {
                agy_slots(dir)
                    .iter()
                    .find_map(|slot| std::fs::read(dir.join(format!("{AGY_TOKEN}{slot}"))).ok())
            }),
        };
        let login: Value = raw
            .and_then(|r| serde_json::from_slice(&r).ok())
            .ok_or_else(|| AGY_NOT_SIGNED_IN.to_owned())?;
        match login["token"]["access_token"].as_str() {
            Some(t) if !t.is_empty() => Ok(login),
            _ => Err(AGY_NOT_SIGNED_IN.into()),
        }
    }

    /// Antigravity refreshes its own login (its store, its lock) when it runs with little left.
    async fn refresh(&self) {
        let Ok(bin) = &self.bin else {
            return tracing::warn!("antigravity: no agy to refresh the login for a sandbox");
        };
        let mut cmd = tokio::process::Command::new(bin);
        cmd.arg("models")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(REFRESH, cmd.status()).await {
            Ok(Ok(s)) if s.success() => {}
            Ok(Ok(s)) => tracing::warn!("antigravity: `agy models` for a sandbox: {s}"),
            Ok(Err(e)) => tracing::warn!("antigravity: `agy models` for a sandbox: {e}"),
            Err(_) => tracing::warn!("antigravity: `agy models` for a sandbox took too long"),
        }
    }
}

/// The keychain item Antigravity keeps its login in on macOS; `None` without one.
async fn keychain(account: &str) -> Result<Option<Vec<u8>>, String> {
    let mut cmd = tokio::process::Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", "gemini", "-a", account, "-w"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(READ, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => out.stdout,
        Ok(Ok(_)) => return Ok(None),
        Ok(Err(e)) => {
            return Err(format!(
                "Reading Antigravity's login from the keychain: {e}"
            ));
        }
        Err(_) => {
            return Err("Reading Antigravity's login from the keychain took too long.".into());
        }
    };
    let text = String::from_utf8_lossy(&out);
    let text = text.trim();
    Ok(Some(match text.strip_prefix("go-keyring-base64:") {
        Some(b) => base64::engine::general_purpose::STANDARD
            .decode(b)
            .map_err(|_| AGY_NOT_SIGNED_IN.to_owned())?,
        None => text.as_bytes().to_vec(),
    }))
}

fn expiry(login: &Value) -> i64 {
    let at = login["token"]["expiry"].as_str().unwrap_or_default();
    chrono::DateTime::parse_from_rfc3339(at).map_or(i64::MAX, |t| t.timestamp())
}

#[async_trait::async_trait]
impl ModelLogin for AntigravityLogin {
    fn provider(&self) -> &str {
        PROVIDER_ANTIGRAVITY
    }

    fn routes(&self) -> Vec<Route> {
        AGY_ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, stale: bool) -> Result<Credential, String> {
        let mut login = self.read().await?;
        if stale || expiry(&login) < chrono::Utc::now().timestamp() + AGY_MARGIN {
            let _one = self.refreshing.lock().await;
            let again = self.read().await?;
            if again["token"]["access_token"] == login["token"]["access_token"] {
                self.refresh().await;
                login = self.read().await?;
            } else {
                login = again;
            }
        }
        let token = login["token"]["access_token"].as_str().unwrap_or_default();
        Ok(Credential {
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            stand_in: AGY_STAND_IN.into(),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        let real = self.read().await?;
        let content = stand_in(&real).to_string().into_bytes();
        // Recur's own folder (`--gemini-dir` of a box's data folder), and Antigravity's default.
        let paths = [
            format!(".config/Recur/acp-home/{PROVIDER_ANTIGRAVITY}/{AGY_TOKEN}"),
            format!(".gemini/{AGY_TOKEN}"),
        ];
        Ok(paths
            .into_iter()
            .map(|path| StandIn {
                path,
                content: content.clone(),
            })
            .collect())
    }
}

/// A login of the same kind as `real`, with nothing of the person's in it.
fn stand_in(real: &Value) -> Value {
    json!({
        "token": {
            "access_token": AGY_STAND_IN,
            "token_type": "Bearer",
            "refresh_token": "1//standin-recur",
            "expiry": NEVER,
        },
        "auth_method": real["auth_method"],
        "unified": real["unified"],
        "id_token_email": "standin@example.com",
    })
}

#[cfg(test)]
mod tests {
    use recur_agent::testing::{FAKE_STAND_IN, FakeLogin};

    use super::*;

    #[test]
    fn an_antigravity_stand_in_keeps_its_kind_and_none_of_the_secrets() {
        // An agy 1.6 sign-in. A field the stand-in drops changes how agy calls Google: without
        // `unified`, its model calls with the real token get 403.
        let real = json!({
            "token": {"access_token": "ya29.real", "token_type": "Bearer", "refresh_token": "1//real", "expiry": "2026-12-05T10:00:00Z"},
            "auth_method": "consumer", "unified": true, "id_token_email": "me@example.com",
        });
        let s = stand_in(&real);
        let text = s.to_string();
        assert!(!text.contains("real") && !text.contains("me@"), "{text}");
        let keys = |v: &Value| {
            v.as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(keys(&s), keys(&real));
        assert_eq!(keys(&s["token"]), keys(&real["token"]));
        assert_eq!(s["auth_method"], "consumer");
        assert_eq!(s["unified"], true);
        assert_eq!(expiry(&s), 4_102_444_800);
        assert_eq!(expiry(&real), 1_796_464_800);
    }

    #[test]
    fn the_unified_antigravity_login_is_read_first_while_it_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(agy_slots(dir.path()), ["", "-unified"]);
        let keychain = dir.path().join("antigravity-unified-session");
        std::fs::write(&keychain, "").unwrap();
        assert_eq!(agy_slots(dir.path()), ["-unified", ""]);
        std::fs::remove_file(keychain).unwrap();
        let file = dir.path().join(format!("{AGY_TOKEN}-unified-session"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        assert_eq!(agy_slots(dir.path()), ["-unified", ""]);
    }

    #[tokio::test]
    async fn opencode_signs_in_with_codex_and_its_own_zen_key() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        let codex: ChatGptLogin = Arc::new(|| {
            let mut l = FakeLogin::new("codex");
            l.routes = vec![CHATGPT];
            Some(Arc::new(l) as Arc<dyn ModelLogin>)
        });
        let l = OpenCodeLogin {
            chatgpt: Some(Arc::clone(&codex)),
            auth: auth.clone(),
        };
        let files = l.stand_ins().await.unwrap();
        let box_auth: Value = serde_json::from_slice(&files[0].content).unwrap();
        assert_eq!(files[0].path, ".local/share/opencode/auth.json");
        assert_eq!(box_auth["openai"]["access"], FAKE_STAND_IN);
        assert_eq!(box_auth["openai"]["expires"], NEVER_MS);
        assert!(box_auth.get("opencode").is_none());
        let zen = &OPENCODE_ROUTES[0];
        let e = l.credential(zen, false).await.unwrap_err();
        assert!(e.contains("opencode auth login"), "{e}");

        std::fs::write(&auth, r#"{"opencode":{"type":"api","key":"sk-zen-real"}}"#).unwrap();
        let c = l.credential(zen, false).await.unwrap();
        assert_eq!(c.stand_in, ZEN_STAND_IN);
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer sk-zen-real".into())]
        );
        let files = l.stand_ins().await.unwrap();
        let text = String::from_utf8(files[0].content.clone()).unwrap();
        assert!(
            !text.contains("sk-zen-real") && text.contains(ZEN_STAND_IN),
            "{text}"
        );

        let alone = OpenCodeLogin {
            chatgpt: None,
            auth: dir.path().join("none.json"),
        };
        assert!(alone.stand_ins().await.is_err(), "no login, no stand-in");
    }
}
