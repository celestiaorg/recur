//! The phone page on Recur's website reaches a host over iroh (`docs/remote.md`, Phone page).
//! Both ends share the protocol names and relays here; `web` is the browser's end.

use iroh::{RelayConfig, RelayMap, RelayUrl};

/// A stream of the same WebSocket frames as the host's `/ws`.
pub const ALPN_WS: &[u8] = b"recur/ws";
/// One `POST /pair` body in, its answer out.
pub const ALPN_PAIR: &[u8] = b"recur/pair";
/// A runner that dials its Manager: the frames of `GET /runner`.
pub const ALPN_RUNNER: &[u8] = b"recur/runner";

/// n0's public relays. Their names end in a dot, for which WebKit refuses the certificate.
pub fn n0_relays() -> RelayMap {
    use iroh::defaults::prod::*;
    [
        NA_EAST_RELAY_HOSTNAME,
        NA_WEST_RELAY_HOSTNAME,
        EU_RELAY_HOSTNAME,
        AP_RELAY_HOSTNAME,
    ]
    .into_iter()
    .filter_map(|h| relay_url(h).ok())
    .map(RelayConfig::from)
    .collect()
}

/// A relay's address, without a final dot in its name.
pub fn relay_url(s: &str) -> Result<RelayUrl, String> {
    let s = s.trim().trim_end_matches('/').trim_end_matches('.');
    let s = if s.contains("://") {
        s.to_owned()
    } else {
        format!("https://{s}")
    };
    if !s.starts_with("https://") && !s.starts_with("http://") {
        return Err(format!("{s:?}: expected an https address"));
    }
    s.parse().map_err(|e| format!("{s:?}: {e}"))
}

#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relays_have_no_final_dot() {
        let map = n0_relays();
        assert_eq!(map.len(), 4);
        for url in map.urls::<Vec<_>>() {
            assert!(!url.as_str().contains(".link."), "{url}");
        }
        assert_eq!(
            relay_url("relay.example.com.").unwrap().as_str(),
            "https://relay.example.com/"
        );
        assert!(relay_url("ftp://x").is_err());
    }
}
