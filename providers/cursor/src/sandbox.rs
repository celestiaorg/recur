//! Cursor in a sandbox (`docs/places.md`, Sandboxes): the box's bridge has a stand-in API key.
//! The SDK trades a key for a bearer at `auth/exchange_user_api_key`, which the Manager's model
//! proxy answers itself with a stand-in bearer that never expires; requests to `api2.cursor.sh`
//! are then signed with the bearer this machine's key is exchanged for, and those to
//! `api.cursor.com` with the key itself. The box's bridge speaks HTTP/1.1 through the proxy
//! ([`crate::bridge`]), and its server config is refused, so nothing moves it to HTTP/2, which
//! would not go through a proxy.

use std::sync::Arc;
use std::time::Duration;

use recur_agent::login::jwt_claims;
use recur_agent::{Credential, ModelLogin, Route, StandIn, Via};
use recur_domain::{PROVIDER_CURSOR, Settings};

const API2: &str = "api2.cursor.sh";
const EXCHANGE: &str = "/auth/exchange_user_api_key";

/// The key a box's bridge has: `crsr_` and 64 characters, as a real one.
pub const STAND_IN_KEY: &str =
    "crsr_standinrecur0000000000000000000000000000000000000000000000000000";
/// The bearer the proxy gives a box for its key: unsigned, expiring in 2100.
const STAND_IN_BEARER: &str =
    "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJleHAiOjQxMDI0NDQ4MDAsInN1YiI6InN0YW5kaW4ifQ.c3RhbmRpbg";

/// What a turn needs; its server config (which could move the run to HTTP/2), analytics and
/// privacy mode are refused.
const ROUTES: &[Route] = &[
    Route::answer(
        "POST",
        API2,
        EXCHANGE,
        r#"{"accessToken":"eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJleHAiOjQxMDI0NDQ4MDAsInN1YiI6InN0YW5kaW4ifQ.c3RhbmRpbg"}"#,
    ),
    Route::signed("POST", API2, "/agent.v1.AgentService/RunSSE"),
    Route::signed("POST", API2, "/aiserver.v1.BidiService/BidiAppend"),
    // Without them the team's policy fails closed and every file tool fails.
    Route::signed(
        "POST",
        API2,
        "/aiserver.v1.DashboardService/GetTeamAdminSettingsOrEmptyIfNotInTeam",
    ),
    Route::signed(
        "POST",
        API2,
        "/aiserver.v1.DashboardService/GetTeamReposOrEmptyIfNotInTeam",
    ),
    Route::signed("GET", "api.cursor.com", "/v1/models"),
];

/// A bearer is exchanged again this long before it expires.
const MARGIN: i64 = 300;
const NOT_CONNECTED: &str =
    "Cursor is not connected there: connect it under Settings → Providers → Cursor.";

/// The bearer this machine's key was exchanged for, and when it expires.
#[derive(Default)]
pub(crate) struct Exchanged {
    key: String,
    bearer: String,
    expires: i64,
}

pub(crate) struct CursorLogin {
    pub key: String,
    /// Kept across logins, one exchange at a time.
    pub exchanged: Arc<tokio::sync::Mutex<Exchanged>>,
    pub api2: String,
}

impl CursorLogin {
    pub fn new(key: &str, exchanged: Arc<tokio::sync::Mutex<Exchanged>>) -> Self {
        Self {
            key: key.trim().to_owned(),
            exchanged,
            api2: format!("https://{API2}"),
        }
    }

    async fn bearer(&self, stale: bool) -> Result<String, String> {
        let now = chrono::Utc::now().timestamp();
        let mut ex = self.exchanged.lock().await;
        if stale || ex.key != self.key || ex.expires < now + MARGIN {
            let bearer = self.exchange().await?;
            let exp = jwt_claims(&bearer).and_then(|c| c["exp"].as_i64());
            *ex = Exchanged {
                key: self.key.clone(),
                expires: exp.unwrap_or(now + 1800),
                bearer,
            };
        }
        Ok(ex.bearer.clone())
    }

    async fn exchange(&self) -> Result<String, String> {
        let http = recur_http::client(|b| b.timeout(Duration::from_secs(30)));
        let res = http
            .post(format!("{}{EXCHANGE}", self.api2))
            .bearer_auth(&self.key)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .map_err(|e| format!("Cursor's key exchange did not answer: {e}"))?;
        let status = res.status();
        if !status.is_success() {
            return Err(format!(
                "Cursor refused this machine's API key ({status}): connect it again under Settings → Providers → Cursor."
            ));
        }
        let body = res.bytes().await.map_err(|e| e.to_string())?;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        match body["accessToken"].as_str() {
            Some(t) if !t.is_empty() => Ok(t.to_owned()),
            _ => Err("Cursor's key exchange answered without a token.".into()),
        }
    }
}

#[async_trait::async_trait]
impl ModelLogin for CursorLogin {
    fn provider(&self) -> &str {
        PROVIDER_CURSOR
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, route: &Route, stale: bool) -> Result<Credential, String> {
        if self.key.is_empty() {
            return Err(NOT_CONNECTED.into());
        }
        let key = |headers| Credential {
            headers,
            stand_in: STAND_IN_KEY.into(),
        };
        if matches!(route.via, Via::Answer(_)) {
            return Ok(key(Vec::new()));
        }
        if route.host != API2 {
            return Ok(key(vec![(
                "authorization".into(),
                format!("Bearer {}", self.key),
            )]));
        }
        let bearer = self.bearer(stale).await?;
        Ok(Credential {
            headers: vec![("authorization".into(), format!("Bearer {bearer}"))],
            stand_in: STAND_IN_BEARER.into(),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        Ok(Vec::new())
    }

    fn sign_in(&self, box_settings: &mut Settings) {
        if !self.key.is_empty() {
            box_settings.cursor_api_key = STAND_IN_KEY.into();
        }
    }
}

pub(crate) type Exchanges = Arc<tokio::sync::Mutex<Exchanged>>;

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    fn route(path: &str) -> Route {
        ROUTES.iter().find(|r| r.path == path).unwrap().clone()
    }

    #[test]
    fn the_stand_ins_are_shaped_as_real_ones_and_expire_in_2100() {
        assert_eq!(STAND_IN_KEY.len(), "crsr_".len() + 64);
        let claims = jwt_claims(STAND_IN_BEARER).unwrap();
        assert_eq!(claims["exp"], 4_102_444_800i64);
        let Via::Answer(json) = route(EXCHANGE).via else {
            panic!("the exchange is answered here");
        };
        let answer: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(answer["accessToken"], STAND_IN_BEARER);
    }

    #[tokio::test]
    async fn the_key_signs_the_rest_api_and_the_exchange_is_never_forwarded() {
        let l = CursorLogin::new("crsr_real", Exchanges::default());
        let models = l.credential(&route("/v1/models"), false).await.unwrap();
        assert_eq!(models.stand_in, STAND_IN_KEY);
        assert_eq!(
            models.headers,
            [("authorization".into(), "Bearer crsr_real".into())]
        );
        let ex = l.credential(&route(EXCHANGE), false).await.unwrap();
        assert_eq!(ex.stand_in, STAND_IN_KEY);
        assert!(ex.headers.is_empty());
        let mut set = Settings::default();
        l.sign_in(&mut set);
        assert_eq!(set.cursor_api_key, STAND_IN_KEY);
    }

    /// Answers each key exchange with `bearer`, keeping the `Authorization` it was sent.
    async fn exchange_server(bearer: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = l.accept().await {
                let mut buf = vec![0; 4096];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let auth = head.lines().find_map(|l| l.strip_prefix("authorization: "));
                kept.lock().push(auth.unwrap_or_default().to_owned());
                let body = format!(r#"{{"accessToken":"{bearer}"}}"#);
                let res = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tcp.write_all(res.as_bytes()).await;
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn api2_is_signed_with_the_exchanged_bearer() {
        let (url, exchanges) = exchange_server("bearer-1").await;
        let exchanges = || exchanges.lock().clone();
        let mut l = CursorLogin::new("crsr_real", Exchanges::default());
        l.api2 = url;
        let run = l
            .credential(&route("/agent.v1.AgentService/RunSSE"), false)
            .await
            .unwrap();
        assert_eq!(run.stand_in, STAND_IN_BEARER);
        assert_eq!(
            run.headers,
            [("authorization".into(), "Bearer bearer-1".into())]
        );
        assert_eq!(exchanges(), ["Bearer crsr_real"]);
        l.credential(&route("/aiserver.v1.BidiService/BidiAppend"), false)
            .await
            .unwrap();
        assert_eq!(exchanges().len(), 1, "kept until it is near its end");
        l.credential(&route("/aiserver.v1.BidiService/BidiAppend"), true)
            .await
            .unwrap();
        assert_eq!(exchanges().len(), 2, "exchanged again when refused");
    }

    #[tokio::test]
    async fn without_a_key_nothing_is_signed_and_the_box_gets_no_stand_in() {
        let l = CursorLogin::new("", Exchanges::default());
        let e = l.credential(&route("/v1/models"), false).await.unwrap_err();
        assert!(e.contains("Settings → Providers → Cursor"), "{e}");
        let mut set = Settings::default();
        l.sign_in(&mut set);
        assert!(set.cursor_api_key.is_empty());
    }
}
