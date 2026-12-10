//! The client address behind an explicitly trusted reverse proxy.
//!
//! `X-Forwarded-For` is whatever the sender says it is, so it is ignored
//! unless the socket peer itself is a proxy the operator named. Then only its
//! rightmost entry counts: that is the address the trusted proxy saw and
//! appended, while everything to its left was supplied by the client.
use axum::http::HeaderMap;
use std::net::IpAddr;

/// `1.2.3.4`, `2001:db8::1`, and the forms some proxies append a port to:
/// `1.2.3.4:5678`, `[2001:db8::1]` and `[2001:db8::1]:5678`.
fn parse(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    if let Ok(address) = entry.parse::<IpAddr>() {
        return Some(address);
    }
    if let Ok(address) = entry.parse::<std::net::SocketAddr>() {
        return Some(address.ip());
    }
    entry
        .strip_prefix('[')?
        .strip_suffix(']')?
        .parse::<std::net::Ipv6Addr>()
        .ok()
        .map(IpAddr::V6)
}

/// `peer`, unless `peer` is one of `trusted`: then the rightmost syntactically
/// valid address in `X-Forwarded-For`, or `peer` when there is none.
pub fn client_addr(peer: IpAddr, headers: &HeaderMap, trusted: &[IpAddr]) -> IpAddr {
    // A dual-stack listener reports an IPv4 proxy as ::ffff:a.b.c.d.
    let canonical = peer.to_canonical();
    if !trusted.iter().any(|t| t.to_canonical() == canonical) {
        return peer;
    }
    // Repeated headers are one list, in order.
    headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.rsplit(','))
        .find_map(parse)
        .unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn a_spoofed_header_from_an_untrusted_peer_is_ignored() {
        let peer = ip("192.168.1.50");
        let spoofed = headers(&["10.0.0.1"]);
        assert_eq!(client_addr(peer, &spoofed, &[]), peer);
        assert_eq!(client_addr(peer, &spoofed, &[ip("127.0.0.1")]), peer);
        // Naming an address in the header does not make it the peer.
        let spoofed = headers(&["127.0.0.1"]);
        assert_eq!(client_addr(peer, &spoofed, &[ip("127.0.0.1")]), peer);
    }

    #[test]
    fn a_trusted_proxy_supplies_the_rightmost_address() {
        let proxy = ip("127.0.0.1");
        let trusted = [proxy, ip("::1")];
        assert_eq!(
            client_addr(proxy, &headers(&["203.0.113.7"]), &trusted),
            ip("203.0.113.7")
        );
        // Entries to the left were sent by the client and prove nothing.
        assert_eq!(
            client_addr(
                proxy,
                &headers(&["10.9.9.9, 198.51.100.2 ,203.0.113.7"]),
                &trusted
            ),
            ip("203.0.113.7")
        );
        // Several header lines form one list.
        assert_eq!(
            client_addr(
                proxy,
                &headers(&["10.9.9.9", "198.51.100.2, 203.0.113.8"]),
                &trusted
            ),
            ip("203.0.113.8")
        );
        assert_eq!(
            client_addr(
                proxy,
                &headers(&["10.9.9.9, 203.0.113.8", "garbage"]),
                &trusted
            ),
            ip("203.0.113.8")
        );
        // The proxy reached a dual-stack listener over IPv4.
        assert_eq!(
            client_addr(ip("::ffff:127.0.0.1"), &headers(&["203.0.113.7"]), &trusted),
            ip("203.0.113.7")
        );
        assert_eq!(
            client_addr(ip("::1"), &headers(&["203.0.113.7"]), &trusted),
            ip("203.0.113.7")
        );
    }

    #[test]
    fn ipv6_and_port_forms_are_understood() {
        let proxy = ip("10.0.0.2");
        let trusted = [proxy];
        for (value, expected) in [
            ("2001:db8::1", "2001:db8::1"),
            ("10.1.1.1, 2001:db8:1:2::9", "2001:db8:1:2::9"),
            ("[2001:db8::1]", "2001:db8::1"),
            ("[2001:db8::1]:4711", "2001:db8::1"),
            ("203.0.113.7:4711", "203.0.113.7"),
        ] {
            assert_eq!(
                client_addr(proxy, &headers(&[value]), &trusted),
                ip(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn garbage_falls_back_to_the_next_valid_entry_or_the_peer() {
        let proxy = ip("10.0.0.2");
        let trusted = [proxy];
        assert_eq!(client_addr(proxy, &HeaderMap::new(), &trusted), proxy);
        for value in [
            "",
            ",",
            "unknown",
            "_hidden, example.org",
            "999.1.1.1",
            "1.2.3",
            "[::1",
            "[10.0.0.1]",
            "2001:db8::1%eth0",
        ] {
            assert_eq!(
                client_addr(proxy, &headers(&[value]), &trusted),
                proxy,
                "{value:?}"
            );
        }
        assert_eq!(
            client_addr(proxy, &headers(&["203.0.113.7, unknown, "]), &trusted),
            ip("203.0.113.7")
        );
        // Not text at all.
        let mut binary = HeaderMap::new();
        binary.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
        );
        assert_eq!(client_addr(proxy, &binary, &trusted), proxy);
    }
}
