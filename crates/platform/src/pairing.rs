//! What a device being paired opens, for `recur host pair` and Settings > Machines.

/// An error for a public address that is not one a browser opens.
pub fn check_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return Ok(());
    }
    Err(format!(
        "{url:?}: expected an address such as https://mini.tailnet.ts.net"
    ))
}

/// The phone page on Recur's website, for a host that phones reach over iroh.
pub const PHONE_PAGE: &str = "https://recur.build/pair/";

/// [`PHONE_PAGE`], or a copy of it that `RECUR_PHONE_PAGE` names (`mise run site:phone` served
/// elsewhere: https, or http on this computer), to try a page that the website does not have yet.
fn phone_page() -> String {
    std::env::var("RECUR_PHONE_PAGE")
        .ok()
        .filter(|p| {
            ["https://", "http://localhost", "http://127.0.0.1"]
                .iter()
                .any(|s| p.starts_with(s))
        })
        .map_or_else(
            || PHONE_PAGE.into(),
            |p| format!("{}/", p.trim_end_matches('/')),
        )
}

/// How a phone reaches a host from the page on Recur's website.
#[derive(Debug, Clone, Copy)]
pub struct Peer<'a> {
    pub node: &'a str,
    /// A paid or self-hosted relay; n0's are looked up by NodeId.
    pub relay: Option<&'a str>,
    /// That relay's login.
    pub token: Option<&'a str>,
}

impl<'a> Peer<'a> {
    /// Of the host's answer to a pairing request (`node`, `relay`).
    pub fn of(reply: &'a serde_json::Value) -> Option<Self> {
        Some(Self {
            node: reply["node"].as_str()?,
            relay: reply["relay"].as_str(),
            token: reply["relayToken"].as_str(),
        })
    }
}

/// What the device opens or pastes, when the host has an address it can reach, and what else to
/// say. A phone opens the link; another desktop pastes the same one into Add a machine.
pub fn link(
    phone: bool,
    code: &str,
    listen: &str,
    url: Option<&str>,
    peer: Option<Peer>,
) -> (Option<String>, String) {
    if let (None, Some(peer)) = (url, peer) {
        let mut link = format!("{}#pair={code}&host={}", phone_page(), peer.node);
        let pairs = [
            ("relay", peer.relay),
            ("token", peer.token.filter(|_| peer.relay.is_some())),
        ];
        for (k, v) in pairs {
            if let Some(v) = v {
                link.push_str(&format!("&{k}="));
                link.extend(url::form_urlencoded::byte_serialize(v.as_bytes()));
            }
        }
        let note = match phone {
            true => {
                "Scan it with the phone's camera. The page comes from Recur's website and reaches this host through a relay, which sees only encrypted traffic. On an iPhone, add Recur to the home screen first, open it from there and tap Scan QR code.\nWith Tailscale, `--url` gives the address of this host's own page instead."
            }
            false => {
                "On the other desktop, paste it in Settings > Machines > Add a machine. On a machine without a screen that this one is to manage, run `recur host join <link>`."
            }
        };
        return (Some(link), note.to_owned());
    }
    let addr = listen.parse::<std::net::SocketAddr>().ok();
    let loopback = addr.is_some_and(|a| a.ip().is_loopback());
    let port = addr.map_or(7391, |a| a.port());
    let base = match url {
        Some(u) => Some(u.trim_end_matches('/').to_owned()),
        None => (!loopback).then(|| format!("http://{listen}")),
    };
    let link = base.as_ref().map(|base| match phone {
        false => format!("{base}/#{code}"),
        // The page reads the code from the fragment, which browsers do not send.
        true => format!("{base}/#pair={code}"),
    });
    let note = match (phone, &base) {
        (false, None) => format!(
            "The host listens on {listen}, so connect over ssh, or pass --url for a QR code (for example after `tailscale serve`)."
        ),
        (true, None) => format!(
            "The host listens on {listen}, which a phone cannot reach. With Tailscale on both:\n\n  tailscale serve --bg {port}\n  recur host pair --kind phone --url https://<the address it prints>\n\nOr open that address on the phone and enter the code above."
        ),
        (true, Some(base)) => {
            let mut note = "Scan it with the phone's camera, or open the address and enter the code. On an iPhone, add Recur to the home screen first and enter the code there.".to_owned();
            if base.starts_with("http://") {
                note.push_str("\nThis address is not HTTPS, so the page works without notifications. `tailscale serve` gives it one.");
            }
            note
        }
        (false, Some(_)) => String::new(),
    };
    (link, note)
}

/// What a pairing link holds, as `(target, code)`: `iroh://<NodeId>[?relay=URL[&token=T]]` for
/// a link to Recur's website, else `wss://` or `ws://` to the address it opens.
pub fn parse_link(link: &str) -> Option<(String, String)> {
    let (base, fragment) = link.trim().split_once('#')?;
    let fragment = fragment.trim_start_matches('/');
    let (mut code, mut node) = (None, None);
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if fragment.contains('=') {
        for (k, v) in url::form_urlencoded::parse(fragment.as_bytes()) {
            match &*k {
                "pair" => code = Some(v.into_owned()),
                "host" => node = Some(v.into_owned()),
                "relay" | "token" => {
                    query.append_pair(&k, &v);
                }
                _ => {}
            }
        }
    } else {
        code = Some(fragment.to_owned());
    }
    let code = code.filter(|c| !c.trim().is_empty())?;
    let query = query.finish();
    let target = match node {
        Some(node) if query.is_empty() => format!("iroh://{node}"),
        Some(node) => format!("iroh://{node}?{query}"),
        None => {
            let base = url::Url::parse(base).ok()?;
            let scheme = match base.scheme() {
                "https" => "wss",
                "http" => "ws",
                _ => return None,
            };
            let port = base.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{scheme}://{}{port}", base.host_str()?)
        }
    };
    Some((target, code))
}

/// What to say of a pasted link that is not one.
pub const NOT_A_LINK: &str = "That is not a pairing link. It looks like https://recur.build/pair/#pair=ABCD-EFGH&host=…, from Settings > Machines > Pair a desktop on the other machine, or from recur host pair there.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phone_gets_a_link_it_can_open_or_how_to_get_one() {
        let phone = |listen, url| link(true, "ABCD-EFGH", listen, url, None);
        let (opens, note) = phone("127.0.0.1:7400", None);
        assert_eq!(opens, None);
        assert!(note.contains("tailscale serve --bg 7400") && note.contains("--url"));
        let (opens, note) = phone("127.0.0.1:7391", Some("https://mini.tail.ts.net/"));
        assert_eq!(
            opens.as_deref(),
            Some("https://mini.tail.ts.net/#pair=ABCD-EFGH")
        );
        assert!(!note.contains("not HTTPS"));
        let (opens, note) = phone("100.64.0.1:7391", None);
        assert_eq!(
            opens.as_deref(),
            Some("http://100.64.0.1:7391/#pair=ABCD-EFGH")
        );
        assert!(note.contains("not HTTPS"));
        let (opens, _) = link(false, "ABCD-EFGH", "100.64.0.1:7391", None, None);
        assert_eq!(opens.as_deref(), Some("http://100.64.0.1:7391/#ABCD-EFGH"));
    }

    #[test]
    fn without_an_address_a_phone_opens_the_website_page_for_the_node() {
        let peer = Peer {
            node: "ab12",
            relay: None,
            token: Some("ignored without a relay"),
        };
        let (opens, note) = link(true, "ABCD-EFGH", "127.0.0.1:7391", None, Some(peer));
        assert_eq!(
            opens.as_deref(),
            Some("https://recur.build/pair/#pair=ABCD-EFGH&host=ab12")
        );
        assert!(note.contains("relay"));
        let relay = Peer {
            relay: Some("https://relay.example.com/"),
            token: None,
            ..peer
        };
        let (opens, _) = link(true, "C", "127.0.0.1:7391", None, Some(relay));
        assert_eq!(
            opens.as_deref(),
            Some(
                "https://recur.build/pair/#pair=C&host=ab12&relay=https%3A%2F%2Frelay.example.com%2F"
            )
        );
        let paid = Peer {
            token: Some("t/1"),
            ..relay
        };
        let (opens, _) = link(false, "C", "127.0.0.1:7391", None, Some(paid));
        let opens = opens.unwrap();
        assert!(opens.ends_with("&token=t%2F1"), "{opens}");
        assert_eq!(
            parse_link(&opens).unwrap().0,
            "iroh://ab12?relay=https%3A%2F%2Frelay.example.com%2F&token=t%2F1"
        );
        let tailnet = Some("https://mini.tail.ts.net");
        let (opens, _) = link(true, "C", "127.0.0.1:7391", tailnet, Some(peer));
        assert_eq!(opens.as_deref(), Some("https://mini.tail.ts.net/#pair=C"));
        let (opens, note) = link(false, "C", "100.64.0.1:7391", None, Some(peer));
        assert_eq!(
            opens.as_deref(),
            Some("https://recur.build/pair/#pair=C&host=ab12")
        );
        assert!(note.contains("Add a machine"));
        let (opens, _) = link(false, "C", "100.64.0.1:7391", None, None);
        assert_eq!(opens.as_deref(), Some("http://100.64.0.1:7391/#C"));
    }

    #[test]
    fn a_link_names_where_to_dial_and_the_code() {
        let parsed = |l: &str| parse_link(l);
        let both = |t: &str, c: &str| Some((t.to_owned(), c.to_owned()));
        assert_eq!(
            parsed("https://recur.build/pair/#pair=ABCD-EFGH&host=ab12"),
            both("iroh://ab12", "ABCD-EFGH")
        );
        assert_eq!(
            parsed(
                " http://localhost:8000/#/pair=C&host=ab12&relay=https%3A%2F%2Fr.example.com%2F "
            ),
            both("iroh://ab12?relay=https%3A%2F%2Fr.example.com%2F", "C")
        );
        assert_eq!(
            parsed("https://mini.tail.ts.net/#pair=C"),
            both("wss://mini.tail.ts.net", "C")
        );
        assert_eq!(
            parsed("http://100.64.0.1:7391/#ABCD-EFGH"),
            both("ws://100.64.0.1:7391", "ABCD-EFGH")
        );
        for bad in [
            "ssh://mini",
            "https://x/#",
            "https://x/#host=ab12",
            "ABCD-EFGH",
        ] {
            assert_eq!(parsed(bad), None, "{bad}");
        }
    }
}
