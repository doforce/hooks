// Which client address a webhook log line names.
//
// A reverse proxy connects from loopback or a private address, so the TCP peer
// alone names the proxy and hides who sent the request. Forwarding headers are
// only read when that peer is on the trusted list, because any direct caller
// can send the same header. The walk is right to left so a client-injected
// X-Forwarded-For entry cannot outrank the address the proxy appended.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (addr_text, prefix_text) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let addr: IpAddr = addr_text.parse().ok()?;
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_text {
            Some(prefix) => prefix.parse::<u8>().ok()?,
            None => bits,
        };
        if prefix > bits {
            return None;
        }
        Some(Self { addr, prefix })
    }

    pub fn contains(&self, addr: IpAddr) -> bool {
        let net = canonical(self.addr);
        let other = canonical(addr);
        match (net, other) {
            (IpAddr::V4(net), IpAddr::V4(other)) => {
                same_prefix(u32::from(net) as u128, u32::from(other) as u128, self.prefix, 32)
            }
            (IpAddr::V6(net), IpAddr::V6(other)) => {
                same_prefix(u128::from(net), u128::from(other), self.prefix, 128)
            }
            _ => false,
        }
    }
}

// A dual-stack listener reports a loopback caller as ::ffff:127.0.0.1, which
// must still count as loopback or the default trusted list would miss it.
pub fn canonical(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => addr,
        },
        other => other,
    }
}

fn same_prefix(net: u128, other: u128, prefix: u8, bits: u32) -> bool {
    if prefix == 0 {
        return true;
    }
    let shift = bits - u32::from(prefix);
    (net >> shift) == (other >> shift)
}

pub fn loopback() -> Vec<IpNet> {
    vec![
        IpNet {
            addr: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
            prefix: 8,
        },
        IpNet {
            addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
            prefix: 128,
        },
    ]
}

fn trusted(trusted: &[IpNet], addr: IpAddr) -> bool {
    trusted.iter().any(|net| net.contains(addr))
}

// The rightmost X-Forwarded-For entry that is not itself a trusted proxy is the
// nearest address the chain vouches for. All entries trusted means the header
// adds nothing and the peer stays the answer.
pub fn forwarded_client(value: &str, trust: &[IpNet]) -> Option<IpAddr> {
    value
        .split(',')
        .rev()
        .filter_map(|entry| entry.trim().parse::<IpAddr>().ok().map(canonical))
        .find(|addr| !trusted(trust, *addr))
}

pub fn resolve(
    peer: IpAddr,
    trust: &[IpNet],
    forwarded_for: Option<&str>,
    real_ip: Option<&str>,
) -> IpAddr {
    let peer = canonical(peer);
    if !trusted(trust, peer) {
        return peer;
    }
    if let Some(addr) = forwarded_for.and_then(|value| forwarded_client(value, trust)) {
        return addr;
    }
    if let Some(addr) = real_ip.and_then(|value| value.trim().parse::<IpAddr>().ok()) {
        return canonical(addr);
    }
    peer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("ip")
    }

    fn net(text: &str) -> IpNet {
        IpNet::parse(text).expect("net")
    }

    #[test]
    fn parses_bare_addresses_and_cidr_ranges() {
        assert_eq!(net("203.0.113.5"), IpNet { addr: ip("203.0.113.5"), prefix: 32 });
        assert_eq!(net("::1"), IpNet { addr: ip("::1"), prefix: 128 });
        assert_eq!(net("10.0.0.0/8"), IpNet { addr: ip("10.0.0.0"), prefix: 8 });
        assert_eq!(net("fd00::/7"), IpNet { addr: ip("fd00::"), prefix: 7 });
        assert!(IpNet::parse("10.0.0.0/33").is_none());
        assert!(IpNet::parse("fd00::/129").is_none());
        assert!(IpNet::parse("10.0.0.0/x").is_none());
        assert!(IpNet::parse("not an address").is_none());
        assert!(IpNet::parse("").is_none());
    }

    #[test]
    fn a_range_matches_only_addresses_under_its_prefix() {
        let private = net("10.0.0.0/8");
        assert!(private.contains(ip("10.255.1.2")));
        assert!(!private.contains(ip("11.0.0.1")));
        assert!(!private.contains(ip("::1")));

        let v6 = net("fd00::/8");
        assert!(v6.contains(ip("fd12::1")));
        assert!(!v6.contains(ip("fe80::1")));
    }

    #[test]
    fn the_default_trusted_list_is_loopback_in_both_families() {
        let loopback = loopback();
        assert!(loopback.iter().any(|net| net.contains(ip("127.0.0.1"))));
        assert!(loopback.iter().any(|net| net.contains(ip("127.9.9.9"))));
        assert!(loopback.iter().any(|net| net.contains(ip("::1"))));
        assert!(!loopback.iter().any(|net| net.contains(ip("192.168.1.5"))));
    }

    #[test]
    fn an_address_mapped_from_ipv4_is_still_loopback() {
        let loopback = loopback();
        assert!(loopback.iter().any(|net| net.contains(ip("::ffff:127.0.0.1"))));
    }

    #[test]
    fn an_untrusted_peer_cannot_choose_the_logged_address() {
        let trust = loopback();
        assert_eq!(
            resolve(ip("198.51.100.7"), &trust, Some("203.0.113.5"), Some("203.0.113.6")),
            ip("198.51.100.7")
        );
    }

    #[test]
    fn a_trusted_peer_uses_the_nearest_untrusted_forwarded_address() {
        let trust = loopback();
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("203.0.113.5, 10.0.0.1"), None),
            ip("10.0.0.1")
        );
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("203.0.113.5, 127.0.0.1"), None),
            ip("203.0.113.5")
        );
    }

    #[test]
    fn a_trusted_chain_skips_every_trusted_hop() {
        let trust = vec![net("127.0.0.0/8"), net("10.0.0.0/8")];
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("203.0.113.5, 10.0.0.4, 127.0.0.1"), None),
            ip("203.0.113.5")
        );
    }

    #[test]
    fn a_header_naming_only_trusted_proxies_leaves_the_peer() {
        let trust = loopback();
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("127.0.0.1"), None),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn x_real_ip_is_used_when_there_is_no_usable_forwarded_chain() {
        let trust = loopback();
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, None, Some(" 203.0.113.9 ")),
            ip("203.0.113.9")
        );
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("junk"), Some("203.0.113.9")),
            ip("203.0.113.9")
        );
        assert_eq!(
            resolve(ip("127.0.0.1"), &trust, Some("junk"), Some("also junk")),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn malformed_forwarded_entries_are_ignored() {
        let trust = loopback();
        assert_eq!(
            forwarded_client("not-an-ip, 203.0.113.5", &trust),
            Some(ip("203.0.113.5"))
        );
        assert_eq!(forwarded_client("", &trust), None);
        assert_eq!(forwarded_client("203.0.113.5:80", &trust), None);
    }
}
