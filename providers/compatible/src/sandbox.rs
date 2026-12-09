//! A compatible endpoint in a sandbox (`docs/places.md`, Sandboxes): the box's engine runs
//! Recur's loop itself, with a stand-in for the endpoint's key and none of its headers, and its
//! requests go through the Manager's model proxy, which sets this machine's key and headers.
//! Only `https` endpoints: anything else is not the proxy's to reach.

use recur_agent::{Credential, ModelLogin, Route, StandIn, Via};
use recur_domain::{CompatibleProvider as Config, Settings};

/// The key a box has for endpoint `id`.
pub fn stand_in_key(id: &str) -> String {
    format!("sk-recur-standin-{id}")
}

pub(crate) struct CompatibleLogin {
    pub config: Config,
}

#[async_trait::async_trait]
impl ModelLogin for CompatibleLogin {
    fn provider(&self) -> &str {
        &self.config.id
    }

    /// Anything below the endpoint's base URL.
    fn routes(&self) -> Vec<Route> {
        let Ok(url) = reqwest::Url::parse(self.config.base_url.trim()) else {
            return Vec::new();
        };
        let (Some(host), "https", None) = (url.host_str(), url.scheme(), url.port()) else {
            return Vec::new();
        };
        let below = format!("{}/*", url.path().trim_end_matches('/'));
        ["POST", "GET"]
            .into_iter()
            .map(|method| Route {
                method,
                host: host.to_owned().into(),
                path: below.clone().into(),
                via: Via::Signed,
            })
            .collect()
    }

    async fn credential(&self, _route: &Route, _stale: bool) -> Result<Credential, String> {
        let mut headers: Vec<(String, String)> = Vec::new();
        let key = self.config.api_key.trim();
        if !key.is_empty() {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        for (k, v) in &self.config.extra_headers {
            let k = k.trim().to_ascii_lowercase();
            headers.retain(|(n, _)| *n != k);
            headers.push((k, v.clone()));
        }
        Ok(Credential {
            headers,
            stand_in: stand_in_key(&self.config.id),
        })
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        Ok(Vec::new())
    }

    fn sign_in(&self, box_settings: &mut Settings) {
        let theirs = box_settings.compatible_providers.iter_mut();
        if let Some(p) = theirs.into_iter().find(|p| p.id == self.config.id) {
            p.api_key = stand_in_key(&p.id);
            p.extra_headers.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(base_url: &str) -> CompatibleLogin {
        CompatibleLogin {
            config: Config {
                id: "router".into(),
                base_url: base_url.into(),
                api_key: "sk-real".into(),
                extra_headers: [
                    ("X-Title".to_owned(), "Recur".to_owned()),
                    ("Authorization".to_owned(), "Key other".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn an_https_endpoint_is_signed_with_its_key_and_headers() {
        let l = login("https://openrouter.ai/api/v1/");
        let routes = l.routes();
        assert_eq!(routes.len(), 2);
        assert!(routes[0].takes("POST", "openrouter.ai", "/api/v1/responses"));
        assert!(!routes[0].takes("POST", "openrouter.ai", "/other"));
        let c = l.credential(&routes[0], false).await.unwrap();
        assert_eq!(c.stand_in, "sk-recur-standin-router");
        assert_eq!(
            c.headers,
            [
                ("authorization".to_owned(), "Key other".to_owned()),
                ("x-title".to_owned(), "Recur".to_owned()),
            ]
        );
        let mut set = Settings {
            compatible_providers: vec![Config {
                id: "router".into(),
                api_key: "sk-real".into(),
                extra_headers: [("X-Title".to_owned(), "Recur".to_owned())].into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        l.sign_in(&mut set);
        assert_eq!(
            set.compatible_providers[0].api_key,
            "sk-recur-standin-router"
        );
        assert!(set.compatible_providers[0].extra_headers.is_empty());
    }

    #[test]
    fn a_plain_or_odd_endpoint_has_no_route() {
        for url in [
            "http://127.0.0.1:11434/v1",
            "https://h.example:8443/v1",
            "nonsense",
        ] {
            assert!(login(url).routes().is_empty(), "{url}");
        }
    }
}
