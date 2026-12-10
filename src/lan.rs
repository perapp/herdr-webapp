//! Chooses the address shown in the LAN URL and QR when listening on every
//! interface. The default route is not enough: a full-tunnel VPN owns it, and a
//! phone on the local network cannot reach the VPN address.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// An IPv4 address on a running broadcast (Ethernet/Wi-Fi) interface. VPN
/// tunnels are point-to-point and never appear here.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Lan {
    addr: Ipv4Addr,
    mask: Ipv4Addr,
}

impl Lan {
    /// Another host address in the same subnet, used only to ask the routing
    /// table which local address reaches this network. Nothing is sent.
    fn neighbour(&self) -> Option<Ipv4Addr> {
        let (addr, mask) = (u32::from(self.addr), u32::from(self.mask));
        if mask.count_zeros() < 2 {
            return None;
        }
        let first = (addr & mask) + 1;
        Some(Ipv4Addr::from(if first == addr {
            first + 1
        } else {
            first
        }))
    }
}

/// The local address the routing table would use to reach `peer`.
fn source_for(peer: Ipv4Addr) -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect((peer, 80)).ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

#[cfg(unix)]
fn lans() -> Vec<Lan> {
    let v4 = |sa: *const libc::sockaddr| {
        // SAFETY: getifaddrs returns valid sockaddr pointers or null; the family
        // is checked before reading it as sockaddr_in.
        unsafe {
            if sa.is_null() || i32::from((*sa).sa_family) != libc::AF_INET {
                return None;
            }
            let sin = &*(sa as *const libc::sockaddr_in);
            Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
        }
    };
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: the list is walked only while owned and freed exactly once.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut next = list;
        while !next.is_null() {
            let ifa = &*next;
            next = ifa.ifa_next;
            let flags = ifa.ifa_flags as i32;
            let wanted = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
            if flags & wanted != wanted || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
            {
                continue;
            }
            if let (Some(addr), Some(mask)) = (v4(ifa.ifa_addr), v4(ifa.ifa_netmask))
                && !addr.is_link_local()
            {
                found.push(Lan { addr, mask });
            }
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(not(unix))]
fn lans() -> Vec<Lan> {
    Vec::new()
}

fn choose(
    lans: &[Lan],
    default_route: Option<Ipv4Addr>,
    source_for: impl Fn(Ipv4Addr) -> Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    let is_lan = |ip: &Ipv4Addr| lans.iter().any(|l| l.addr == *ip);
    default_route
        .filter(is_lan)
        // Several interfaces can share a subnet (Wi-Fi plus a dock); let the
        // routing table name the one the system actually prefers.
        .or_else(|| {
            lans.iter()
                .find_map(|l| l.neighbour().and_then(&source_for).filter(is_lan))
        })
        .or_else(|| lans.first().map(|l| l.addr))
        .or(default_route)
}

/// The address another device on the local network should use to reach us.
pub fn address() -> IpAddr {
    choose(&lans(), source_for(Ipv4Addr::new(192, 0, 2, 1)), source_for)
        .map_or(IpAddr::from([127, 0, 0, 1]), IpAddr::V4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lan(addr: [u8; 4]) -> Lan {
        Lan {
            addr: addr.into(),
            mask: Ipv4Addr::new(255, 255, 255, 0),
        }
    }

    #[test]
    fn a_vpn_default_route_does_not_replace_the_lan_address() {
        let vpn = Ipv4Addr::new(10, 64, 136, 201);
        let lans = [lan([192, 168, 1, 182]), lan([192, 168, 1, 102])];
        // The routing table prefers the second interface for the shared subnet.
        let routed = |peer| (peer == Ipv4Addr::new(192, 168, 1, 1)).then_some(lans[1].addr);
        assert_eq!(choose(&lans, Some(vpn), routed), Some(lans[1].addr));
        assert_eq!(choose(&lans, Some(vpn), |_| Some(vpn)), Some(lans[0].addr));
    }

    #[test]
    fn the_default_route_is_kept_when_it_is_the_lan_or_nothing_else_exists() {
        let lans = [lan([192, 168, 1, 182]), lan([172, 17, 0, 1])];
        assert_eq!(
            choose(&lans, Some(lans[1].addr), |_| None),
            Some(lans[1].addr)
        );
        let only = Ipv4Addr::new(10, 64, 136, 201);
        assert_eq!(choose(&[], Some(only), |_| None), Some(only));
        assert_eq!(choose(&[], None, |_| None), None);
    }

    #[test]
    fn the_probe_is_another_host_in_the_same_subnet() {
        assert_eq!(
            lan([192, 168, 1, 182]).neighbour(),
            Some([192, 168, 1, 1].into())
        );
        assert_eq!(
            lan([192, 168, 1, 1]).neighbour(),
            Some([192, 168, 1, 2].into())
        );
        let host = Lan {
            addr: [10, 0, 0, 1].into(),
            mask: [255, 255, 255, 255].into(),
        };
        assert_eq!(host.neighbour(), None);
    }
}
