//! Which addresses a host may listen on, and which a client may reach without TLS.

use std::net::{IpAddr, SocketAddr};

pub const DEFAULT_PORT: u16 = 7391;

#[derive(Debug, thiserror::Error)]
#[error(
    "{0} is not a loopback or tailnet address: traffic there would not be encrypted. Pass --allow-unencrypted to listen anyway"
)]
pub struct ListenError(SocketAddr);

/// Loopback and tailnet addresses; anything else only when `allow_unencrypted`.
pub fn check_listen(addr: SocketAddr, allow_unencrypted: bool) -> Result<(), ListenError> {
    if allow_unencrypted || private(addr.ip()) {
        Ok(())
    } else {
        Err(ListenError(addr))
    }
}

/// Loopback, or Tailscale's `100.64.0.0/10` and `fd7a:115c:a1e0::/48`.
pub(crate) fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || (a == 100 && b & 0b1100_0000 == 64)
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_and_tailnet_without_the_flag() {
        for ok in [
            "127.0.0.1:1",
            "[::1]:1",
            "100.64.0.1:1",
            "100.127.255.255:1",
            "[fd7a:115c:a1e0::5]:1",
            "[::ffff:127.0.0.1]:1",
        ] {
            assert!(check_listen(ok.parse().unwrap(), false).is_ok(), "{ok}");
        }
        for bad in [
            "0.0.0.0:1",
            "[::]:1",
            "192.168.1.2:1",
            "100.63.0.1:1",
            "100.128.0.1:1",
            "[fd7a:115c:a1e1::5]:1",
            "[::ffff:10.0.0.1]:1",
        ] {
            let addr = bad.parse().unwrap();
            assert!(check_listen(addr, false).is_err(), "{bad}");
            assert!(check_listen(addr, true).is_ok(), "{bad}");
        }
    }
}
