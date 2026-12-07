//! Which network addresses discovery requests may reach.
//!
//! Catalog and card URLs come from documents a third party controls, so the
//! client must not be steered at internal services. Public addresses are
//! always allowed. Loopback is allowed only for `localhost` names and
//! loopback literals, so a public name cannot be rebound to `127.0.0.1`.
//! Private ranges are allowed only when the caller opts in. Link-local
//! (including cloud instance metadata), unspecified, broadcast, multicast and
//! reserved addresses are never allowed. Configured proxy hosts are exempt,
//! because a proxied request resolves only the proxy's name.
//!
//! The ranges match rmcp's OAuth metadata policy.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

const PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

impl AddressClass {
    fn of(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(v4) => Self::of_v4(v4),
            IpAddr::V6(v6) => embedded_ipv4(v6).map_or_else(|| Self::of_v6(v6), Self::of_v4),
        }
    }

    fn of_v4(addr: Ipv4Addr) -> Self {
        let [a, b, ..] = addr.octets();
        if addr.is_loopback() {
            Self::Loopback
        } else if addr.is_private() || (a == 100 && (64..=127).contains(&b)) {
            Self::Private
        } else if addr.is_link_local()
            || addr.is_broadcast()
            || addr.is_unspecified()
            || addr.is_multicast()
            || a == 0
            || (a == 198 && matches!(b, 18 | 19))
        {
            Self::Blocked
        } else {
            Self::Public
        }
    }

    fn of_v6(addr: Ipv6Addr) -> Self {
        let segments = addr.segments();
        if addr.is_loopback() {
            Self::Loopback
        } else if (segments[0] & 0xfe00) == 0xfc00 {
            Self::Private
        } else if addr.is_unspecified()
            || addr.is_multicast()
            || (segments[0] & 0xffc0) == 0xfe80
            || segments[..2] == [0x2001, 0]
            || segments[..3] == [0x64, 0xff9b, 1]
        {
            Self::Blocked
        } else {
            Self::Public
        }
    }
}

/// The IPv4 address inside IPv4-mapped, IPv4-compatible, NAT64
/// (`64:ff9b::/96`) and 6to4 (`2002::/16`) addresses.
fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let [a, b, c, d, e, f, g, h] = addr.segments();
    let low = Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
    match [a, b, c, d, e, f] {
        [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
        [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
        [0x2002, ..] => Some(Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
        _ => None,
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn is_localhost_name(host: &str) -> bool {
    let host = normalize_host(host);
    host == "localhost" || host.ends_with(".localhost")
}

/// Whether `url` names this machine, the only place plain HTTP is accepted.
pub(crate) fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => is_localhost_name(domain),
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        None => false,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AddressPolicy {
    allow_private: bool,
    unfiltered_hosts: Arc<[String]>,
}

impl AddressPolicy {
    pub(crate) fn new(allow_private: bool) -> Self {
        Self::with_proxies(
            allow_private,
            PROXY_ENV_VARS
                .iter()
                .filter_map(|var| std::env::var(var).ok()),
        )
    }

    fn with_proxies(allow_private: bool, proxies: impl IntoIterator<Item = String>) -> Self {
        let unfiltered_hosts = proxies
            .into_iter()
            .filter_map(|proxy| {
                let proxy = if proxy.contains("://") {
                    proxy
                } else {
                    format!("http://{proxy}")
                };
                Url::parse(&proxy).ok()?.host_str().map(normalize_host)
            })
            .collect();
        Self {
            allow_private,
            unfiltered_hosts,
        }
    }

    fn allows(&self, class: AddressClass, loopback_name: bool) -> bool {
        match class {
            AddressClass::Public => true,
            AddressClass::Loopback => loopback_name,
            AddressClass::Private => self.allow_private,
            AddressClass::Blocked => false,
        }
    }

    /// Checks an IP-literal host, which reqwest connects to without resolving.
    pub(crate) fn allows_url(&self, url: &Url) -> bool {
        match url.host() {
            Some(Host::Ipv4(v4)) => self.allows(AddressClass::of(v4.into()), true),
            Some(Host::Ipv6(v6)) => self.allows(AddressClass::of(v6.into()), true),
            Some(Host::Domain(_)) => true,
            None => false,
        }
    }
}

impl Resolve for AddressPolicy {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.clone();
        Box::pin(async move {
            let host = normalize_host(name.as_str());
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if policy.unfiltered_hosts.contains(&host) {
                return Ok(Box::new(resolved.into_iter()) as Addrs);
            }
            let loopback_name = is_localhost_name(&host);
            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|addr| policy.allows(AddressClass::of(addr.ip()), loopback_name))
                .collect();
            if allowed.is_empty() {
                return Err(format!("no address of `{host}` may be used for discovery").into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(addr: &str) -> AddressClass {
        AddressClass::of(addr.parse().unwrap())
    }

    #[test]
    fn classifies_addresses() {
        for public in [
            "93.184.216.34",
            "2606:2800:220:1::1",
            "::ffff:93.184.216.34",
        ] {
            assert_eq!(class(public), AddressClass::Public, "{public}");
        }
        for loopback in ["127.0.0.1", "127.1.2.3", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(class(loopback), AddressClass::Loopback, "{loopback}");
        }
        for private in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "fd00::1",
        ] {
            assert_eq!(class(private), AddressClass::Private, "{private}");
        }
        for blocked in [
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "fe80::1",
            "::",
            "ff02::1",
            "2001::1",
            "64:ff9b:1::1",
            "::ffff:169.254.169.254",
            "2002:a9fe:a9fe::",
        ] {
            assert_eq!(class(blocked), AddressClass::Blocked, "{blocked}");
        }
    }

    #[test]
    fn literal_hosts_follow_the_policy() {
        let strict = AddressPolicy::with_proxies(false, []);
        let open = AddressPolicy::with_proxies(true, []);
        let url = |s: &str| Url::parse(s).unwrap();

        assert!(strict.allows_url(&url("https://93.184.216.34/")));
        assert!(strict.allows_url(&url("http://127.0.0.1:8080/")));
        assert!(strict.allows_url(&url("https://example.com/")));
        assert!(!strict.allows_url(&url("https://10.0.0.4/")));
        assert!(open.allows_url(&url("https://10.0.0.4/")));
        assert!(!open.allows_url(&url("http://169.254.169.254/latest/meta-data")));
        assert!(!open.allows_url(&url("https://[fe80::1]/")));
    }

    #[test]
    fn only_localhost_names_may_resolve_to_loopback() {
        let policy = AddressPolicy::with_proxies(false, []);
        assert!(policy.allows(AddressClass::Loopback, is_localhost_name("localhost.")));
        assert!(policy.allows(AddressClass::Loopback, is_localhost_name("api.localhost")));
        assert!(!policy.allows(AddressClass::Loopback, is_localhost_name("evil.example")));
    }

    #[test]
    fn proxy_hosts_are_recorded() {
        let policy = AddressPolicy::with_proxies(
            false,
            [
                "proxy.corp:3128".to_owned(),
                "http://Other.Proxy./".to_owned(),
            ],
        );
        assert_eq!(&*policy.unfiltered_hosts, ["proxy.corp", "other.proxy"]);
    }

    #[tokio::test]
    async fn resolving_a_public_name_to_loopback_is_refused() {
        let policy = AddressPolicy::with_proxies(false, []);
        let localhost = policy.resolve("localhost".parse().unwrap()).await;
        assert!(localhost.is_ok());
        let loopback_literal_as_name = policy.resolve("127.0.0.1".parse().unwrap()).await;
        assert!(loopback_literal_as_name.is_err());
    }
}
