//! Which addresses are this computer's, which are the home network's, and
//! how Home Assistant can reach the pictures.
//!
//! "Private" here is what Python's `ipaddress` calls private, because 1.11
//! decides with that and the two builds must agree on which address a feed
//! may listen on: the reserved ranges count, Tailscale's 100.64.0.0/10 does
//! not.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use url::Url;

/// The IPv4 ranges Python's `ipaddress` calls private (its list for 3.13).
const PRIVATE_V4: [(Ipv4Addr, u8); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 0, 170), 31),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];

fn within(ip: Ipv4Addr, network: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix)) };
    u32::from(ip) & mask == u32::from(network) & mask
}

/// Private, as Python's `IPv4Address.is_private`.
pub fn is_private_v4(ip: Ipv4Addr) -> bool {
    // Two addresses inside 192.0.0.0/24 are global by the same registry.
    if ip == Ipv4Addr::new(192, 0, 0, 9) || ip == Ipv4Addr::new(192, 0, 0, 10) {
        return false;
    }
    PRIVATE_V4.iter().any(|(network, prefix)| within(ip, *network, *prefix))
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    // Unique local addresses; loopback and link-local are asked for separately.
    ip.segments()[0] & 0xfe00 == 0xfc00
}

fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    ip.segments()[0] & 0xffc0 == 0xfe80
}

/// Private, loopback or link-local: an address a browser on the home network
/// can be sent back to.
pub fn private_loopback_or_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_v4(ip) || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => is_private_v6(ip) || ip.is_loopback() || is_link_local_v6(ip),
    }
}

/// Whether `ip` is on the local network (or Tailscale), not the internet.
pub fn nearby(ip: IpAddr) -> bool {
    private_loopback_or_link_local(ip)
        || matches!(ip, IpAddr::V4(ip) if within(ip, Ipv4Addr::new(100, 64, 0, 0), 10))
}

/// A private IPv4 address that is a place on a home network: not loopback,
/// not link-local, not unspecified.
fn is_home_ip(ip: Ipv4Addr) -> bool {
    is_private_v4(ip) && !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified())
}

/// Best guess at this computer's main address (nothing is sent).
pub fn local_ip() -> Ipv4Addr {
    let probe = || -> std::io::Result<IpAddr> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))?;
        socket.connect(("8.8.8.8", 80))?;
        Ok(socket.local_addr()?.ip())
    };
    match probe() {
        Ok(IpAddr::V4(ip)) => ip,
        _ => Ipv4Addr::LOCALHOST,
    }
}

/// One of this computer's addresses on the home network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanAddress {
    pub ip: Ipv4Addr,
    /// 24 for a 255.255.255.0 network.
    pub prefix: u8,
    pub interface: String,
}

fn vpn_name() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)tailscale|wireguard|zerotier|openvpn|nordlynx|tap-|^(ts|tun|tap|utun|wg|zt|feth|ppp|ipsec)\d*$",
        )
        .expect("a fixed pattern")
    })
}

fn virtual_name() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)^(docker|br-[0-9a-f]{12}|veth|virbr|lxcbr|lxdbr|podman|cni|flannel|cali|vmnet|vboxnet|bridge1\d\d)|virtualbox|vmware|hyper-v|vethernet|wsl",
        )
        .expect("a fixed pattern")
    })
}

/// Sort and filter interface addresses the way 1.11 does. Apart from
/// `lan_addresses` so that it can be tested with made-up interfaces.
fn home_addresses(interfaces: Vec<LanAddress>, default: Ipv4Addr) -> Vec<LanAddress> {
    let mut found: Vec<LanAddress> = interfaces
        .into_iter()
        .filter(|address| is_home_ip(address.ip))
        // Interfaces that never lead to the home network: VPNs...
        .filter(|address| !vpn_name().is_match(&address.interface))
        // ...and the private switches of containers and virtual machines. A
        // Hyper-V switch can carry the real network, so the name only counts
        // against an interface that is not the way out.
        .filter(|address| address.ip == default || !virtual_name().is_match(&address.interface))
        .collect();
    let rank = |address: &LanAddress| {
        let octets = address.ip.octets();
        let family = match (octets[0], octets[1]) {
            (192, 168) => 0,
            (10, _) => 1,
            _ => 2,
        };
        (address.ip != default, family)
    };
    // Stable, so interfaces keep the system's order within a rank.
    found.sort_by_key(rank);
    found
}

/// This computer's addresses on the home network, best first: the interface
/// that leads to the internet comes first. Loopback, VPNs and the switches of
/// containers and virtual machines are left out.
pub fn lan_addresses() -> Vec<LanAddress> {
    let default = local_ip();
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return if is_home_ip(default) {
            vec![LanAddress { ip: default, prefix: 24, interface: String::new() }]
        } else {
            Vec::new()
        };
    };
    let addresses = interfaces
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => {
                Some(LanAddress { ip: v4.ip, prefix: v4.prefixlen, interface: interface.name })
            }
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect();
    home_addresses(addresses, default)
}

/// The address other devices at home can use for this computer.
pub fn lan_ip() -> Option<Ipv4Addr> {
    lan_addresses().first().map(|address| address.ip)
}

/// Whether `ip` belongs to this computer: only then can it be bound.
pub fn own_address(ip: Ipv4Addr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

/// This computer's address on the network that leads to `ip` (sends nothing).
pub fn address_facing(ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect((ip, 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

/// The IPv4 address of `host`, if it has one.
pub fn resolve(host: &str) -> Option<Ipv4Addr> {
    if host.is_empty() {
        return None;
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Some(ip);
    }
    (host, 0).to_socket_addrs().ok()?.find_map(|address| match address.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    })
}

/// The host of a URL as it is written, without the brackets of an IPv6 address.
pub fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.trim_matches(['[', ']']).to_string()))
        .unwrap_or_default()
}

/// Whether two addresses are the same Home Assistant: the same port, and the
/// same host by name or by the address the name has.
pub fn same_place(a: &str, b: &str) -> bool {
    let (Ok(first), Ok(second)) = (Url::parse(a), Url::parse(b)) else { return false };
    // A port that is the scheme's own counts as none.
    if first.port() != second.port() {
        return false;
    }
    let (first, second) = (host_of(a), host_of(b));
    if first == second {
        return true;
    }
    match (resolve(&first), resolve(&second)) {
        (Some(one), Some(other)) => one == other,
        _ => false,
    }
}

/// An unencrypted address made of a private number, such as
/// `http://192.168.1.20:8123`.
pub fn plain_local(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else { return false };
    parsed.scheme() == "http"
        && host_of(url).parse::<IpAddr>().is_ok_and(|ip| match ip {
            IpAddr::V4(ip) => is_private_v4(ip),
            IpAddr::V6(ip) => is_private_v6(ip) || ip.is_loopback() || is_link_local_v6(ip),
        })
}

/// Whether this runs in a container (Docker, Podman, Kubernetes).
pub fn in_container() -> bool {
    cfg!(target_os = "linux")
        && (Path::new("/.dockerenv").exists()
            || Path::new("/run/.containerenv").exists()
            || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some())
}

/// Whether this is a container on its own private network, where nothing on
/// the home network can find or reach it (Docker without host networking).
pub fn isolated_container() -> bool {
    if !in_container() {
        return false;
    }
    // Docker Desktop: even "host" networking is the network of a hidden VM.
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let release = release.to_lowercase();
    if release.contains("linuxkit") || release.contains("microsoft") {
        return true;
    }
    let net = Path::new("/sys/class/net");
    if net.join("docker0").exists() {
        return false; // only visible from the host's own network
    }
    let ip = local_ip();
    let Some(name) = lan_addresses()
        .into_iter()
        .find(|address| address.ip == ip)
        .map(|address| address.interface)
        .filter(|name| !name.is_empty())
    else {
        return true;
    };
    // A veth pair has its other end outside the container. A macvlan or VLAN
    // also points elsewhere, but is a real place on the home network.
    let Ok(uevent) = std::fs::read_to_string(net.join(&name).join("uevent")) else {
        return false;
    };
    if ["DEVTYPE=macvlan", "DEVTYPE=ipvlan", "DEVTYPE=vlan"]
        .iter()
        .any(|kind| uevent.contains(kind))
    {
        return false;
    }
    match (
        std::fs::read_to_string(net.join(&name).join("iflink")),
        std::fs::read_to_string(net.join(&name).join("ifindex")),
    ) {
        (Ok(link), Ok(index)) => link != index,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn private_is_what_python_calls_private() {
        for private in [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.20",
            "127.0.0.1",
            "169.254.3.4",
            "192.0.2.2",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.9",
            "192.0.0.1",
            "0.1.2.3",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_private_v4(v4(private)), "{private}");
        }
        // Tailscale's range is not private, nor are the two global addresses
        // inside 192.0.0.0/24, nor anything ordinary.
        for public in ["100.64.0.1", "100.100.100.100", "192.0.0.9", "192.0.0.10", "8.8.8.8"] {
            assert!(!is_private_v4(v4(public)), "{public}");
        }
        for edge in ["172.15.255.255", "172.32.0.0", "192.169.0.1", "198.20.0.0", "11.0.0.0"] {
            assert!(!is_private_v4(v4(edge)), "{edge}");
        }
    }

    #[test]
    fn nearby_is_the_home_network_or_tailscale() {
        for near in ["192.168.1.5", "127.0.0.1", "169.254.1.1", "100.101.102.103", "10.0.0.8"] {
            assert!(nearby(IpAddr::V4(v4(near))), "{near}");
        }
        for far in ["8.8.8.8", "100.128.0.1", "1.1.1.1"] {
            assert!(!nearby(IpAddr::V4(v4(far))), "{far}");
        }
        assert!(nearby("::1".parse().unwrap()));
        assert!(nearby("fd12:3456::1".parse().unwrap()));
        assert!(nearby("fe80::1".parse().unwrap()));
        assert!(!nearby("2001:4860:4860::8888".parse().unwrap()));
    }

    #[test]
    fn home_addresses_leave_out_vpns_and_virtual_switches_and_put_the_way_out_first() {
        let interface = |ip: &str, name: &str| LanAddress {
            ip: v4(ip),
            prefix: 24,
            interface: name.to_string(),
        };
        let all = vec![
            interface("127.0.0.1", "lo"),
            interface("172.17.0.1", "docker0"),
            interface("10.8.0.2", "tun0"),
            interface("100.101.102.103", "tailscale0"),
            interface("10.0.0.5", "eth1"),
            interface("192.168.1.20", "wlan0"),
            interface("172.20.0.2", "eth0"),
            interface("192.168.122.1", "virbr0"),
            interface("8.8.4.4", "wan0"),
        ];
        let names = |found: Vec<LanAddress>| -> Vec<String> {
            found.into_iter().map(|address| address.interface).collect()
        };
        // The way out first, then 192.168, then 10, then the rest.
        assert_eq!(names(home_addresses(all.clone(), v4("172.20.0.2"))), ["eth0", "wlan0", "eth1"]);
        assert_eq!(names(home_addresses(all.clone(), v4("10.0.0.5"))), ["eth1", "wlan0", "eth0"]);
        // A virtual switch counts when it is the way out.
        assert_eq!(
            names(home_addresses(all.clone(), v4("172.17.0.1"))),
            ["docker0", "wlan0", "eth1", "eth0"]
        );
        // A VPN never does.
        assert_eq!(names(home_addresses(all, v4("10.8.0.2"))), ["wlan0", "eth1", "eth0"]);
    }

    #[test]
    fn two_addresses_are_the_same_place_by_port_and_host() {
        assert!(same_place("http://127.0.0.1:8123", "http://127.0.0.1:8123"));
        assert!(same_place("http://localhost:8123", "http://127.0.0.1:8123"));
        assert!(!same_place("http://127.0.0.1:8123", "http://127.0.0.1:8124"));
        assert!(!same_place("http://127.0.0.1:8123", "http://127.0.0.1"));
        assert!(!same_place("http://10.0.0.1:8123", "http://10.0.0.2:8123"));
        assert!(!same_place("not an address", "http://10.0.0.2:8123"));
    }

    #[test]
    fn a_plain_local_address_is_http_to_a_private_number() {
        assert!(plain_local("http://192.168.1.20:8123"));
        assert!(plain_local("http://127.0.0.1:8123"));
        assert!(!plain_local("https://192.168.1.20:8123"));
        assert!(!plain_local("http://homeassistant.local:8123"));
        assert!(!plain_local("http://100.64.0.5:8123"));
        assert!(!plain_local("http://8.8.8.8:8123"));
    }

    #[test]
    fn a_name_resolves_to_its_ipv4_address() {
        assert_eq!(resolve("127.0.0.1"), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(resolve("localhost"), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(resolve(""), None);
        assert!(own_address(Ipv4Addr::LOCALHOST));
        assert!(!own_address(v4("203.0.113.77")));
        assert_eq!(address_facing(Ipv4Addr::LOCALHOST), Some(Ipv4Addr::LOCALHOST));
    }
}
