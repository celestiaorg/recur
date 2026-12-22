//! Which push endpoints a host posts to. The phone names the endpoint, so without this a phone
//! token could aim the host at its own network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

const MAX_ENDPOINT: usize = 2048;

/// Reads an endpoint: https on the usual port, with no credentials and no literal address that
/// is not public. Names are checked when they resolve.
pub(super) fn parse(endpoint: &str) -> Result<Url, &'static str> {
    if endpoint.len() > MAX_ENDPOINT {
        return Err("the push endpoint is too long");
    }
    let url = Url::parse(endpoint).map_err(|_| "the push endpoint is not a URL")?;
    if url.scheme() != "https" || url.port().is_some() {
        return Err("the push endpoint must be https on port 443");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the push endpoint must not have credentials");
    }
    let public = match url.host() {
        Some(Host::Ipv4(ip)) => public(ip.into()),
        Some(Host::Ipv6(ip)) => public(ip.into()),
        Some(Host::Domain(_)) => true,
        None => false,
    };
    if !public {
        return Err(NOT_PUBLIC);
    }
    Ok(url)
}

pub(super) const NOT_PUBLIC: &str = "the push endpoint is not a public address";

/// Not this machine, its networks, a tailnet, or a range with another meaning.
pub(super) fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let special = a == 0
        || a == 127
        || a >= 224
        || (a == 100 && b & 0b1100_0000 == 64)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && b & 0b1111_1110 == 18)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113);
    !special && !ip.is_private() && !ip.is_link_local()
}

/// Global unicast, less the ranges in it that embed an IPv4 address or are reserved.
fn public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000
        && a != 0x2002
        && !(a == 0x2001 && b < 0x200)
        && !(a == 0x2001 && b == 0xdb8)
}

/// Resolves names to public addresses only. The connection goes to the address that was checked.
pub(super) struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if found.is_empty() || !found.iter().all(|a| public(a.ip())) {
                return Err(NOT_PUBLIC.into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_https_endpoints() {
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://web.push.apple.com/Qx",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
            "https://1.1.1.1/x",
            "https://[2606:4700:4700::1111]/x",
        ] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://fcm.googleapis.com/x",
            "https://fcm.googleapis.com:8443/x",
            "https://user:pw@fcm.googleapis.com/x",
            "https://user@fcm.googleapis.com/x",
            "https://127.0.0.1/x",
            "https://127.1/x",
            "https://2130706433/x",
            "https://0x7f.1/x",
            "https://0.0.0.0/x",
            "https://10.0.0.8/x",
            "https://172.16.3.4/x",
            "https://192.168.1.1/x",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/x",
            "https://198.18.0.1/x",
            "https://224.0.0.1/x",
            "https://255.255.255.255/x",
            "https://[::1]/x",
            "https://[::]/x",
            "https://[fe80::1]/x",
            "https://[fd7a:115c:a1e0::1]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://[64:ff9b::7f00:1]/x",
            "https://[2002:7f00:1::]/x",
            "https://[2001:db8::1]/x",
            "https://[2001:0:1::1]/x",
            "file:///etc/passwd",
            "not a url",
            "",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse(&format!("https://a.test/{}", "x".repeat(MAX_ENDPOINT))).is_err());
    }

    #[tokio::test]
    async fn a_name_for_this_machine_does_not_resolve() {
        let found = PublicOnly.resolve("localhost".parse().unwrap()).await;
        assert_eq!(found.err().unwrap().to_string(), NOT_PUBLIC);
    }
}
