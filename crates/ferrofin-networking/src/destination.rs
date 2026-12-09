//! The address policy of an outbound fetch: which destinations a client may
//! not reach ([`is_private_address`], [`DestinationPolicy`]) and the vetted
//! resolution that applies it to a name ([`resolve_vetted`]).
//!
//! This is the pure part of the guard; the resolver, the allow-lists and the
//! guarded client that use it live in `ferrofin-providers`
//! (`destination`, `GuardedHttp`), and the static remote stream relay in
//! `ferrofin-api` applies it to redirect hops.

use std::net::{IpAddr, SocketAddr};

use async_trait::async_trait;

/// Whether an address is in a range the private-destination policy denies
/// by default: loopback, link-local (incl. cloud metadata services),
/// RFC1918, CGNAT (`100.64.0.0/10` — Tailscale's default range), IPv6 ULA,
/// and the reserved/multicast blocks a public HTTP fetch should never
/// target. An IPv6 address that carries an IPv4 one reaches that IPv4 host,
/// so it takes the IPv4 rule: IPv4-mapped (`::ffff:0:0/96`),
/// IPv4-compatible (`::/96`, RFC 4291), NAT64 (`64:ff9b::/96`, RFC 6052) and
/// 6to4 (`2002::/16`, RFC 3056). The local-use NAT64 prefix `64:ff9b:1::/48`
/// (RFC 8215) is not globally reachable, so it is private whatever it
/// embeds.
///
/// The CGNAT and reserved-block checks are open-coded because
/// `Ipv4Addr::is_shared`/`is_reserved` are still nightly-only and we pin
/// stable.
#[must_use]
pub fn is_private_address(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()               // 224.0.0.0/4
                // CGNAT 100.64.0.0/10 (Tailscale, carrier NAT).
                || (a == 100 && (64..128).contains(&b))
                // Benchmarking 198.18.0.0/15.
                || (a == 198 && (b == 18 || b == 19))
                // IETF protocol assignments 192.0.0.0/24.
                || (a == 192 && b == 0 && v4.octets()[2] == 0)
                // Reserved for future use 240.0.0.0/4 (excl. broadcast, above).
                || a >= 240
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            let segments = v6.segments();
            let from_segments =
                |hi: u16, lo: u16| std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
            // `to_ipv4` is the mapped and the compatible form; `::1` and `::`
            // are caught above, since the compatible form reads them as
            // `0.0.0.1` and `0.0.0.0`.
            let embedded = v6.to_ipv4().or_else(|| match segments {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => {
                    Some(from_segments(hi, lo))
                }
                _ => None,
            });
            if let Some(v4) = embedded {
                return is_private_address(IpAddr::V4(v4));
            }
            v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
                || matches!(segments, [0x64, 0xff9b, 1, ..])
        }
    }
}

/// Which destinations a guarded fetch refuses.
#[async_trait]
pub trait DestinationPolicy: Send + Sync {
    /// Whether `host` (a URL's host: a name, or an address literal) may not
    /// be reached at `address`.
    async fn refuses(&self, host: &str, address: IpAddr) -> bool;
}

/// A plain address test: [`is_private_address`] for "every private address,
/// whatever the host", or a test's relaxed rule.
#[async_trait]
impl DestinationPolicy for fn(IpAddr) -> bool {
    async fn refuses(&self, _host: &str, address: IpAddr) -> bool {
        self(address)
    }
}

/// Why a destination was refused. Carried through reqwest's error chain by
/// [`PublicOnlyResolver`], so a caller can tell its user exactly that. It
/// also carries a failed lookup of a proxy's own name.
#[derive(Debug)]
pub enum DestinationRefused {
    /// The name resolves to an address the policy denies.
    Private {
        /// The URL's host.
        host: String,
        /// The address the policy denies.
        address: IpAddr,
    },
    /// The name does not resolve.
    Unresolvable {
        /// The name looked up: the URL's host, or a proxy's.
        host: String,
        /// The resolver's error.
        error: std::io::Error,
    },
    /// The name resolves to nothing.
    Empty {
        /// The name looked up: the URL's host, or a proxy's.
        host: String,
    },
}

impl std::fmt::Display for DestinationRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Private { host, address } => {
                write!(f, "`{host}` resolves to the private address {address}")
            }
            Self::Unresolvable { host, error } => write!(f, "could not resolve `{host}`: {error}"),
            Self::Empty { host } => write!(f, "`{host}` resolved to no addresses"),
        }
    }
}

impl std::error::Error for DestinationRefused {}

/// Resolves `host` with the system lookup, which blocks, on a blocking
/// thread (as reqwest's own resolver does). `port` only completes the
/// socket addresses.
///
/// # Errors
/// The lookup failed, or found no address.
pub async fn lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, DestinationRefused> {
    let name = host.to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
        std::net::ToSocketAddrs::to_socket_addrs(&(name.as_str(), port))
            .map(Iterator::collect::<Vec<_>>)
    })
    .await
    .map_err(|join| DestinationRefused::Unresolvable {
        host: host.to_owned(),
        error: std::io::Error::other(join),
    })?;
    let addresses = resolved.map_err(|error| DestinationRefused::Unresolvable {
        host: host.to_owned(),
        error,
    })?;
    if addresses.is_empty() {
        return Err(DestinationRefused::Empty {
            host: host.to_owned(),
        });
    }
    Ok(addresses)
}

/// Resolves `host` and checks every address it has against `policy`: one
/// refused address refuses the name, since the connection may use any.
///
/// # Errors
/// The name does not resolve, or `policy` refuses one of its addresses.
pub async fn resolve_vetted(
    policy: &dyn DestinationPolicy,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, DestinationRefused> {
    let addresses = lookup(host, port).await?;
    for address in &addresses {
        if policy.refuses(host, address.ip()).await {
            return Err(DestinationRefused::Private {
                host: host.to_owned(),
                address: address.ip(),
            });
        }
    }
    Ok(addresses)
}
