//! Connect-time check for the hosts a redirect names.
//!
//! The redirect policy sees a URL, not an address, so it can refuse
//! `http://169.254.169.254/` but not a DNS name that resolves there. This
//! module closes that gap without touching any other fetch:
//!
//! 1. The policy calls [`RedirectGuard::watch_hop`] for every hop. A hop to a
//!    different host that is outside the crawl is recorded.
//! 2. [`GuardedResolver`] wraps the client's resolver. For a recorded name it
//!    drops loopback, private, link-local and other internal addresses, and
//!    fails the lookup when none are left. The connection uses only the
//!    addresses returned here, so a DNS answer that changes between the check
//!    and the connect (rebinding) gains nothing.
//!
//! Names that are never recorded resolve exactly as before: the start host,
//! hosts inside the crawl's subdomain or TLD scope, the configured proxies
//! and anything fetched directly. A crawl whose start host is itself internal
//! (an intranet or a local dev server) turns the guard off, because its
//! redirects are expected to stay inside.
//!
//! Limits: with a proxy the proxy resolves the target, so this check does not
//! see the address; filter egress at the proxy. Browser fetches do not use
//! this client.

use crate::client::dns::{Addrs, Name, Resolve, Resolving};
use crate::{CaseInsensitiveString, RelativeSelectors};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use url::{Host, Url};

/// Most redirect hosts one client remembers. Past this the guard filters
/// every name outside the crawl instead of forgetting one it should watch.
const MAX_WATCHED: usize = 16_384;

/// Lookups refused because every address was internal, process-wide.
static BLOCKED_LOOKUPS: AtomicU64 = AtomicU64::new(0);
/// Lookups this process refused because a redirect host resolved only to
/// internal addresses. A rollout reads this to see what the guard stops.
pub fn blocked_lookups_total() -> u64 {
    BLOCKED_LOOKUPS.load(Ordering::Relaxed)
}

/// Proxy hosts from the environment, read once per process. The HTTP client
/// also reads these, so an operator's proxy can come from here.
static ENV_PROXY_HOSTS: LazyLock<Box<[Box<str>]>> = LazyLock::new(|| {
    [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .filter_map(|var| std::env::var(var).ok().as_deref().and_then(proxy_host))
    .collect()
});

/// The error text for a refused lookup. Starts like the redirect policy's
/// own refusal so both read the same in logs.
pub const BLOCKED_MESSAGE: &str = "SSRF blocked: redirect target resolves to an internal address";

/// One bit per first octet: set when every address under it is internal.
/// 0.0.0.0/8 "this network", 10.0.0.0/8 private, 127.0.0.0/8 loopback,
/// 224.0.0.0/4 multicast, 240.0.0.0/4 reserved and broadcast.
const V4_WHOLE: [u64; 4] = octet_bits(&[0, 10, 127], 224);

/// One bit per first octet: set when some addresses under it are internal,
/// so the `match` in [`is_internal_v4`] decides.
const V4_PART: [u64; 4] = octet_bits(&[100, 168, 169, 172, 192, 198, 203], 256);

const fn octet_bits(octets: &[usize], from: usize) -> [u64; 4] {
    let mut bits = [0u64; 4];
    let mut i = 0;
    while i < octets.len() {
        bits[octets[i] / 64] |= 1 << (octets[i] % 64);
        i += 1;
    }
    let mut a = from;
    while a < 256 {
        bits[a / 64] |= 1 << (a % 64);
        a += 1;
    }
    bits
}

/// IPv4 space a redirect must not reach.
///
/// The rule is the IANA IPv4 special-purpose registry: every block it does
/// not mark globally reachable is internal, plus multicast and the one
/// public address a cloud serves its own VMs from. A new range belongs in
/// the tables above or this match, and in `SPECIAL_V4` in the tests below.
///
/// Most addresses are decided by one table lookup on the first octet, so
/// a public address costs about as much as the narrower check this replaced.
pub fn is_internal_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, d] = v4.octets();
    let (word, bit) = (usize::from(a >> 6), 1u64 << (a & 63));
    if V4_WHOLE[word] & bit != 0 {
        return true;
    }
    if V4_PART[word] & bit == 0 {
        return false;
    }
    match a {
        // 100.64.0.0/10 shared address space (RFC 6598).
        100 => b & 0xc0 == 64,
        // 168.63.129.16, a cloud platform address in public space.
        168 => [b, c, d] == [63, 129, 16],
        // 169.254.0.0/16 link-local.
        169 => b == 254,
        // 172.16.0.0/12 private.
        172 => b & 0xf0 == 16,
        192 => match b {
            // 192.0.0.0/24 protocol assignments and 192.0.2.0/24
            // documentation.
            0 => c == 0 || c == 2,
            // 192.168.0.0/16 private.
            168 => true,
            _ => false,
        },
        // 198.18.0.0/15 benchmarking and 198.51.100.0/24 documentation.
        198 => b & 0xfe == 18 || (b == 51 && c == 100),
        // 203.0.113.0/24 documentation.
        203 => b == 0 && c == 113,
        _ => false,
    }
}

/// The IPv4 address that an IPv6 address carries in one of these forms:
///
/// - IPv4-mapped, `::ffff:0:0/96`;
/// - IPv4-compatible, `::/96`;
/// - NAT64, the well-known `64:ff9b::/96`;
/// - 6to4, `2002::/16`, with the address in bits 16 to 47.
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    match v6.segments() {
        [0, 0, 0, 0, 0, 0xffff, hi, lo]
        | [0, 0, 0, 0, 0, 0, hi, lo]
        | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo]
        | [0x2002, hi, lo, _, _, _, _, _] => Some(v4_from(hi, lo)),
        _ => None,
    }
}

/// The IPv4 address in an ISATAP interface identifier, `::0:5efe:a.b.c.d`
/// or `::200:5efe:a.b.c.d` under any /64 prefix (RFC 5214).
fn isatap_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    match v6.segments() {
        [_, _, _, _, 0 | 0x200, 0x5efe, hi, lo] => Some(v4_from(hi, lo)),
        _ => None,
    }
}

fn v4_from(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// IPv6 space a redirect must not reach.
///
/// The IPv6 side of [`is_internal_v4`]: the blocks the IANA IPv6
/// special-purpose registry does not mark globally reachable, plus
/// multicast, plus every form that carries an internal IPv4 address.
pub fn is_internal_v6(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        // fc00::/7 unique local, the IPv6 side of RFC 1918.
        || s[0] & 0xfe00 == 0xfc00
        // fe80::/10 link-local and the retired fec0::/10 site-local.
        || s[0] & 0xff80 == 0xfe80
        // ff00::/8 multicast.
        || s[0] & 0xff00 == 0xff00
        // 2001::/23 protocol assignments, Teredo (2001::/32) included.
        || (s[0] == 0x2001 && s[1] & 0xfe00 == 0)
        // 2001:db8::/32 and 3fff::/20 documentation.
        || (s[0] == 0x2001 && s[1] == 0xdb8)
        || (s[0] == 0x3fff && s[1] & 0xf000 == 0)
        // 100::/64 discard-only, 100:0:0:1::/64 dummy prefix and
        // 5f00::/16 segment routing.
        || (s[..3] == [0x100, 0, 0] && s[3] <= 1)
        || s[0] == 0x5f00
        // 64:ff9b:1::/48 is NAT64 for local use, with a prefix length this
        // check cannot know, so the whole block is internal.
        || s[..3] == [0x64, 0xff9b, 1]
        || embedded_ipv4(v6).is_some_and(is_internal_v4)
        || isatap_ipv4(v6).is_some_and(is_internal_v4)
}

/// Whether `ip` is in space a redirect must not reach.
pub fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_v4(v4),
        IpAddr::V6(v6) => is_internal_v6(v6),
    }
}

/// A host name without its one trailing dot.
fn bare(name: &str) -> &str {
    name.strip_suffix('.').unwrap_or(name)
}

/// The host of a proxy address such as `http://user:pass@host:port`.
fn proxy_host(addr: &str) -> Option<Box<str>> {
    let parsed = Url::parse(addr)
        .ok()
        .or_else(|| Url::parse(&format!("http://{addr}")).ok())?;
    match parsed.host()? {
        Host::Domain(name) => Some(bare(name).to_ascii_lowercase().into()),
        _ => None,
    }
}

/// Hosts the operator added to the crawl, as the configuration holds them.
pub type ExternalHosts = Arc<hashbrown::HashSet<CaseInsensitiveString>>;

/// Per-client record of the redirect hosts whose addresses must be checked.
pub struct RedirectGuard {
    /// The crawl's start host when it is a DNS name.
    seed: Option<Box<str>>,
    /// The start URL's explicit port. The crawl's selectors carry it in
    /// the host, so a scope check has to try `name:port` as well.
    seed_port: Option<u16>,
    /// Proxy hosts. They resolve to whatever the operator configured.
    proxies: Box<[Box<str>]>,
    /// Link selectors for a subdomain or TLD crawl, so a host inside the
    /// crawl is treated like the start host.
    scope: Option<RelativeSelectors>,
    /// Hosts the operator added to the crawl by name. Trusted like the
    /// start host. A wildcard entry is not a name and trusts nothing.
    external: Option<ExternalHosts>,
    /// Redirect hosts outside the crawl, lowercase, without a trailing dot.
    /// Built on the first such hop, so a client that never sees one holds
    /// no table.
    watched: OnceLock<dashmap::DashMap<Box<str>, ()>>,
    /// How many names `watched` holds. Zero means no lookup needs a probe.
    watched_len: AtomicUsize,
    /// Set when `watched` is full: every host outside the crawl is checked.
    watch_all: AtomicBool,
    /// False when every target fetch of this client goes through a proxy.
    /// The proxy resolves the target then, so there is nothing to record.
    watching: bool,
    /// Set when the operator opted out or the start host is internal.
    off: AtomicBool,
    /// Set once the start host's addresses have been seen.
    seed_seen: AtomicBool,
}

impl RedirectGuard {
    /// Build the guard for one client.
    ///
    /// `seed` is the crawl's start URL, `proxy_addrs` every proxy the client
    /// may dial, `scope` the crawl's selectors when subdomains or TLDs are
    /// on, and `allow_internal` the operator's opt-out.
    pub fn new<'a>(
        seed: Option<&Url>,
        proxy_addrs: impl IntoIterator<Item = &'a str>,
        scope: Option<RelativeSelectors>,
        allow_internal: bool,
    ) -> Self {
        Self::with_options(seed, proxy_addrs, scope, allow_internal, None, false)
    }

    /// [`Self::new`], plus the hosts the operator added to the crawl and
    /// whether every target fetch goes through a proxy.
    pub fn with_options<'a>(
        seed: Option<&Url>,
        proxy_addrs: impl IntoIterator<Item = &'a str>,
        scope: Option<RelativeSelectors>,
        allow_internal: bool,
        external: Option<ExternalHosts>,
        proxied: bool,
    ) -> Self {
        let mut off = allow_internal;
        let mut seed_seen = true;
        let mut seed_name = None;

        match seed.and_then(Url::host) {
            Some(Host::Ipv4(v4)) => off |= is_internal_v4(v4),
            Some(Host::Ipv6(v6)) => off |= is_internal_v6(v6),
            Some(Host::Domain(name)) => {
                let local = bare(name);
                if local.eq_ignore_ascii_case("localhost")
                    || local.to_ascii_lowercase().ends_with(".localhost")
                {
                    off = true;
                } else {
                    // Its addresses decide once the client resolves it.
                    seed_seen = false;
                    seed_name = Some(bare(name).to_ascii_lowercase().into());
                }
            }
            None => {}
        }

        let mut proxies: Vec<Box<str>> = proxy_addrs.into_iter().filter_map(proxy_host).collect();
        proxies.extend(ENV_PROXY_HOSTS.iter().cloned());

        Self {
            seed: seed_name,
            seed_port: seed.and_then(Url::port),
            proxies: proxies.into(),
            scope,
            external: external.filter(|hosts| !hosts.is_empty()),
            watched: OnceLock::new(),
            watched_len: AtomicUsize::new(0),
            watch_all: AtomicBool::new(false),
            watching: !proxied,
            off: AtomicBool::new(off),
            // A proxy resolves the start host, so this client never sees it.
            seed_seen: AtomicBool::new(seed_seen || proxied),
        }
    }

    /// Check every name this client resolves, not only the hosts redirects
    /// name: nothing but a proxy host is trusted, and an internal start
    /// host does not turn the guard off. For a caller that fetches URLs it
    /// was handed and must never reach an internal address.
    pub fn refuse_all(mut self) -> Self {
        self.seed = None;
        self.seed_port = None;
        self.scope = None;
        self.external = None;
        self.off = AtomicBool::new(false);
        self.seed_seen = AtomicBool::new(true);
        self.watch_all = AtomicBool::new(true);
        self
    }

    /// Whether the guard checks nothing for this client.
    #[inline]
    pub fn is_off(&self) -> bool {
        self.off.load(Ordering::Relaxed)
    }

    /// Whether `name` is the start host, a proxy, or inside the crawl.
    fn trusted(&self, name: &str) -> bool {
        if self
            .seed
            .as_deref()
            .is_some_and(|seed| seed.eq_ignore_ascii_case(name))
            || self.proxies.iter().any(|p| p.eq_ignore_ascii_case(name))
        {
            return true;
        }
        if let Some(scope) = &self.scope {
            let in_scope = |host: &str| {
                crate::page::parent_host_match(
                    Some(host),
                    &scope.0,
                    &scope.1[0],
                    &scope.2,
                    &scope.0,
                )
            };
            if in_scope(name) {
                return true;
            }
            // Link admission retries with the port; so does this.
            if let Some(port) = self.seed_port {
                use std::fmt::Write as _;
                let mut with_port =
                    crate::compact_str::CompactString::with_capacity(name.len() + 6);
                let _ = write!(with_port, "{name}:{port}");
                if in_scope(&with_port) {
                    return true;
                }
            }
        }
        self.external
            .as_ref()
            .is_some_and(|hosts| hosts.contains::<CaseInsensitiveString>(&name.into()))
    }

    /// The name of a hop that leaves the previous host for one outside the
    /// crawl. `None` for every hop the guard leaves alone.
    fn foreign_hop<'u>(&self, url: &'u Url, previous: &[Url]) -> Option<&'u str> {
        if self.is_off() {
            return None;
        }
        let Some(Host::Domain(name)) = url.host() else {
            // The policy already judged a literal address.
            return None;
        };
        let name = bare(name);
        let same_host = previous
            .last()
            .and_then(Url::host_str)
            .is_some_and(|prev| bare(prev).eq_ignore_ascii_case(name));
        if same_host || self.trusted(name) {
            return None;
        }
        Some(name)
    }

    /// Record the hop's host when it leaves the crawl, so its addresses are
    /// checked when the client resolves it.
    pub fn watch_hop(&self, url: &Url, previous: &[Url]) {
        if !self.watching || self.watch_all.load(Ordering::Relaxed) {
            return;
        }
        let Some(name) = self.foreign_hop(url, previous) else {
            return;
        };
        if self.watched_len.load(Ordering::Relaxed) >= MAX_WATCHED {
            self.watch_all.store(true, Ordering::Relaxed);
            log::warn!("redirect guard: {MAX_WATCHED} redirect hosts on one client, checking every host outside the crawl");
            return;
        }
        // Few shards: one client's redirects do not contend like a
        // process-wide map, and the default costs kilobytes per client.
        let watched = self
            .watched
            .get_or_init(|| dashmap::DashMap::with_shard_amount(4));
        // `url` lowercases a domain host, so this allocates once per new name.
        if !watched.contains_key(name) && watched.insert(name.into(), ()).is_none() {
            self.watched_len.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether the addresses of `name` must be filtered.
    fn filters(&self, name: &str) -> bool {
        if !self.watching || self.is_off() {
            return false;
        }
        if self.watch_all.load(Ordering::Relaxed) {
            return !self.trusted(bare(name));
        }
        // The usual lookup ends here: three loads, no table touched.
        if self.watched_len.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let name = bare(name);
        self.watched
            .get()
            .is_some_and(|watched| watched.contains_key(name))
    }

    /// Whether this lookup is the first sight of the start host.
    fn is_unseen_seed(&self, name: &str) -> bool {
        !self.seed_seen.load(Ordering::Relaxed)
            && self
                .seed
                .as_deref()
                .is_some_and(|seed| seed.eq_ignore_ascii_case(bare(name)))
    }

    /// Note the start host's addresses. A start host that lives inside
    /// turns the guard off. One internal address beside a public one does
    /// not: a public site must not switch the check off with a mixed answer.
    fn see_seed(&self, addrs: &[SocketAddr]) {
        if !addrs.is_empty() && addrs.iter().all(|addr| is_internal_ip(addr.ip())) {
            self.off.store(true, Ordering::Relaxed);
        }
        self.seed_seen.store(true, Ordering::Relaxed);
    }
}

/// The client resolver, with the addresses of watched names filtered.
pub struct GuardedResolver {
    guard: Arc<RedirectGuard>,
    /// The resolver the client used before, `None` for the system resolver.
    inner: Option<Arc<dyn Resolve>>,
}

impl GuardedResolver {
    /// Wrap `inner`, or the system resolver when it is `None`.
    pub fn new(guard: Arc<RedirectGuard>, inner: Option<Arc<dyn Resolve>>) -> Self {
        Self { guard, inner }
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The lookup reqwest's default resolver does: `getaddrinfo` on the blocking
/// pool, port 0.
async fn system_lookup(host: &str) -> Result<Vec<SocketAddr>, BoxError> {
    Ok(tokio::net::lookup_host((host, 0)).await?.collect())
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let filter = self.guard.filters(name.as_str());
        let seed = !filter && self.guard.is_unseen_seed(name.as_str());

        // The usual lookup: hand it straight to the wrapped resolver.
        if !filter && !seed {
            if let Some(inner) = &self.inner {
                return inner.resolve(name);
            }
        }

        let guard = self.guard.clone();
        let inner = self.inner.clone();

        Box::pin(async move {
            let name_text: Box<str> = name.as_str().into();
            let mut addrs: Vec<SocketAddr> = match inner {
                Some(inner) => inner.resolve(name).await?.collect(),
                None => system_lookup(&name_text).await?,
            };

            if seed {
                guard.see_seed(&addrs);
            } else if filter {
                addrs.retain(|addr| !is_internal_ip(addr.ip()));
                if addrs.is_empty() {
                    BLOCKED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                    log::warn!(
                        "redirect refused: {} resolves only to internal addresses",
                        name_text
                    );
                    let blocked: BoxError = Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        BLOCKED_MESSAGE,
                    ));
                    return Err(blocked);
                }
            }

            let addrs: Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// Resolves every name to the one address it was built with.
    struct Fixed(IpAddr);

    impl Resolve for Fixed {
        fn resolve(&self, _name: Name) -> Resolving {
            let addr = SocketAddr::new(self.0, 0);
            Box::pin(async move {
                let addrs: Addrs = Box::new(std::iter::once(addr));
                Ok(addrs)
            })
        }
    }

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url parses")
    }

    fn guard(seed: &str) -> Arc<RedirectGuard> {
        Arc::new(RedirectGuard::new(Some(&url(seed)), [], None, false))
    }

    async fn lookup(
        guard: &Arc<RedirectGuard>,
        ip: &str,
        name: &str,
    ) -> Result<Vec<IpAddr>, String> {
        let resolver = GuardedResolver::new(
            guard.clone(),
            Some(Arc::new(Fixed(ip.parse().expect("test ip parses")))),
        );
        resolver
            .resolve(Name::from_str(name).expect("test name parses"))
            .await
            .map(|addrs| addrs.map(|a| a.ip()).collect())
            .map_err(|e| e.to_string())
    }

    /// Every IPv4 block the guard treats as internal, as first and last
    /// address. Keep in step with the match in `is_internal_v4`.
    const SPECIAL_V4: [(&str, &str); 16] = [
        ("0.0.0.0", "0.255.255.255"),
        ("10.0.0.0", "10.255.255.255"),
        ("100.64.0.0", "100.127.255.255"),
        ("127.0.0.0", "127.255.255.255"),
        ("168.63.129.16", "168.63.129.16"),
        ("169.254.0.0", "169.254.255.255"),
        ("172.16.0.0", "172.31.255.255"),
        ("192.0.0.0", "192.0.0.255"),
        ("192.0.2.0", "192.0.2.255"),
        ("192.168.0.0", "192.168.255.255"),
        ("198.18.0.0", "198.19.255.255"),
        ("198.51.100.0", "198.51.100.255"),
        ("203.0.113.0", "203.0.113.255"),
        ("224.0.0.0", "239.255.255.255"),
        ("240.0.0.0", "255.255.255.254"),
        ("255.255.255.255", "255.255.255.255"),
    ];

    #[test]
    fn every_special_ipv4_block_is_internal_and_its_neighbours_are_not() {
        let internal = |n: u32| is_internal_v4(Ipv4Addr::from(n));
        for (first, last) in SPECIAL_V4 {
            let lo = u32::from(first.parse::<Ipv4Addr>().unwrap());
            let hi = u32::from(last.parse::<Ipv4Addr>().unwrap());
            for n in [lo, lo + (hi - lo) / 2, hi] {
                assert!(internal(n), "{} in {first}..{last}", Ipv4Addr::from(n));
            }
            // The address on each side is public unless another block owns it.
            for n in [lo.checked_sub(1), hi.checked_add(1)].into_iter().flatten() {
                let owned = SPECIAL_V4.iter().any(|(f, l)| {
                    let f = u32::from(f.parse::<Ipv4Addr>().unwrap());
                    let l = u32::from(l.parse::<Ipv4Addr>().unwrap());
                    (f..=l).contains(&n)
                });
                assert_eq!(internal(n), owned, "{} beside {first}", Ipv4Addr::from(n));
            }
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "192.88.99.1",
            "223.255.255.255",
        ] {
            assert!(!is_internal_v4(public.parse().unwrap()), "{public}");
        }
    }

    /// The first-octet tables and the match agree with `SPECIAL_V4` for every
    /// first and second octet. Only 192.0.0, 192.0.2, 198.51.100 and
    /// 203.0.113 depend on the third octet, so those third octets and 255 are
    /// enough; the /32 is checked above.
    #[test]
    fn every_ipv4_slash_16_matches_the_block_table() {
        let blocks: Vec<(u32, u32)> = SPECIAL_V4
            .iter()
            .map(|(f, l)| {
                (
                    u32::from(f.parse::<Ipv4Addr>().unwrap()),
                    u32::from(l.parse::<Ipv4Addr>().unwrap()),
                )
            })
            .filter(|(f, l)| l > f)
            .collect();
        for net in 0..1u32 << 16 {
            for n in [0u32, 2, 100, 113, 255].map(|c| net << 16 | c << 8 | 0xfe) {
                let want = blocks.iter().any(|&(f, l)| (f..=l).contains(&n));
                assert_eq!(
                    is_internal_v4(Ipv4Addr::from(n)),
                    want,
                    "{}",
                    Ipv4Addr::from(n)
                );
            }
        }
    }

    #[test]
    fn every_special_ipv6_block_is_internal() {
        for ip in [
            "::",
            "::1",
            "fc00::1",
            "fdff:ffff::1",
            "fd00:ec2::254",
            "fe80::1",
            "febf::1",
            "fec0::1",
            "feff::1",
            "ff02::1",
            "ffff::1",
            // 2001::/23, Teredo included.
            "2001::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2001:1ff:ffff::1",
            "2001:db8::1",
            "3fff::1",
            "3fff:fff:ffff::1",
            "100::1",
            "100:0:0:1::1",
            "5f00::1",
            // Local-use NAT64, whatever it carries.
            "64:ff9b:1::808:808",
            // Forms that carry an internal IPv4 address.
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::6464:64c8",
            "2002:a9fe:a9fe::",
            "2002:6464:64c8::1",
            "2002:c612:1::",
            "2606:4700::5efe:10.0.0.5",
            "2606:4700::200:5efe:169.254.169.254",
        ] {
            assert!(is_internal_v6(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "2001:200::1",
            "2001:db9::1",
            "3fff:1000::1",
            "100:0:0:2::1",
            "fbff::1",
            "fe7f::1",
            "64:ff9b::808:808",
            "64:ff9b:2::808:808",
            "::ffff:8.8.8.8",
            "2002:808:808::",
            "2606:4700::5efe:8.8.8.8",
        ] {
            assert!(!is_internal_v6(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn watched_name_with_an_internal_address_is_refused() {
        for ip in [
            "169.254.169.254",
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "100.64.0.1",
            "100.100.100.200",
            "198.18.0.1",
            "192.0.0.192",
            "168.63.129.16",
            "::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:6464:64c8::",
            "::100.100.100.200",
        ] {
            let guard = guard("https://example.com/");
            assert!(lookup(&guard, "93.184.216.34", "example.com").await.is_ok());
            guard.watch_hop(
                &url("http://metadata.attacker.test/latest/meta-data/"),
                &[url("https://example.com/")],
            );
            let err = lookup(&guard, ip, "metadata.attacker.test")
                .await
                .expect_err("an internal answer is refused");
            assert_eq!(err, BLOCKED_MESSAGE, "{ip}");
            // A trailing dot names the same host.
            assert!(lookup(&guard, ip, "metadata.attacker.test.").await.is_err());
        }
    }

    #[tokio::test]
    async fn watched_name_with_a_public_address_resolves() {
        let guard = guard("https://example.com/");
        guard.watch_hop(&url("https://other.test/"), &[url("https://example.com/")]);
        assert_eq!(
            lookup(&guard, "93.184.216.34", "other.test").await,
            Ok(vec!["93.184.216.34".parse().unwrap()])
        );
    }

    #[tokio::test]
    async fn names_no_redirect_named_are_untouched() {
        let guard = guard("https://example.com/");
        // A proxy, a cache host, a link target: none came from a redirect.
        assert!(lookup(&guard, "10.0.0.9", "proxy.corp.test").await.is_ok());
        assert!(lookup(&guard, "127.0.0.1", "cache.local.test")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn same_host_and_start_host_hops_are_not_watched() {
        let guard = guard("https://example.com/");
        guard.watch_hop(
            &url("https://example.com/login"),
            &[url("https://www.example.com/")],
        );
        guard.watch_hop(&url("https://cdn.test/b"), &[url("https://cdn.test/a")]);
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn an_internal_start_host_turns_the_guard_off() {
        // A literal internal address or a local name: off from the start.
        for seed in [
            "http://127.0.0.1:3000/",
            "http://10.0.0.5/",
            "http://localhost:8080/",
        ] {
            let guard = guard(seed);
            assert!(guard.is_off(), "{seed}");
            guard.watch_hop(&url("http://sso.corp.test/"), &[url(seed)]);
            assert!(lookup(&guard, "10.0.0.7", "sso.corp.test").await.is_ok());
        }
        // A DNS name that resolves inside: off once it is resolved.
        let guard = guard("http://wiki.corp.test/");
        assert!(!guard.is_off());
        assert!(lookup(&guard, "10.0.0.6", "wiki.corp.test").await.is_ok());
        assert!(guard.is_off());
        guard.watch_hop(
            &url("http://sso.corp.test/"),
            &[url("http://wiki.corp.test/")],
        );
        assert!(lookup(&guard, "10.0.0.7", "sso.corp.test").await.is_ok());
    }

    #[tokio::test]
    async fn the_opt_out_restores_the_old_behavior() {
        let guard = Arc::new(RedirectGuard::new(
            Some(&url("https://example.com/")),
            [],
            None,
            true,
        ));
        let hop = url("http://127.0.0.1.nip.io/");
        let from = [url("https://example.com/")];
        guard.watch_hop(&hop, &from);
        assert!(lookup(&guard, "127.0.0.1", "127.0.0.1.nip.io")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn proxy_hosts_are_never_filtered() {
        let guard = Arc::new(RedirectGuard::new(
            Some(&url("https://example.com/")),
            [
                "http://user:pass@proxy.corp.test:8080",
                "socks5://10.0.0.3:1080",
            ],
            None,
            false,
        ));
        // A page cannot poison the proxy's own lookup by redirecting to it.
        guard.watch_hop(
            &url("http://proxy.corp.test/"),
            &[url("https://example.com/")],
        );
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 0);
        assert!(lookup(&guard, "10.0.0.3", "proxy.corp.test").await.is_ok());
    }

    #[tokio::test]
    async fn hosts_inside_the_crawl_scope_are_trusted() {
        let seed = "https://www.example.com/";
        let scope = crate::page::get_page_selectors(seed, true, false);
        let guard = Arc::new(RedirectGuard::new(Some(&url(seed)), [], Some(scope), false));
        guard.watch_hop(&url("https://intranet.example.com/"), &[url(seed)]);
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 0);
        guard.watch_hop(&url("https://evil.test/"), &[url(seed)]);
        assert!(lookup(&guard, "10.0.0.8", "intranet.example.com")
            .await
            .is_ok());
        assert!(lookup(&guard, "10.0.0.8", "evil.test").await.is_err());
    }

    #[tokio::test]
    async fn a_full_watch_list_filters_every_outside_host() {
        let guard = guard("https://example.com/");
        assert!(lookup(&guard, "93.184.216.34", "example.com").await.is_ok());
        let from = [url("https://example.com/")];
        for i in 0..=MAX_WATCHED {
            guard.watch_hop(&url(&format!("https://h{i}.test/")), &from);
        }
        assert!(guard.watch_all.load(Ordering::Relaxed));
        guard.watch_hop(&url("https://late.test/"), &from);
        assert!(lookup(&guard, "10.0.0.1", "late.test").await.is_err());
        assert!(lookup(&guard, "10.0.0.1", "example.com").await.is_ok());
    }

    #[tokio::test]
    async fn a_proxied_client_records_nothing() {
        let guard = Arc::new(RedirectGuard::with_options(
            Some(&url("https://example.com/")),
            ["http://proxy.corp.test:8080"],
            None,
            false,
            None,
            true,
        ));
        let from = [url("https://example.com/")];
        for i in 0..100 {
            guard.watch_hop(&url(&format!("https://h{i}.test/")), &from);
        }
        assert!(guard.watched.get().is_none(), "no table is built");
        // Whatever this client resolves is a proxy host: never filtered.
        assert!(lookup(&guard, "10.0.0.3", "other-proxy.corp.test")
            .await
            .is_ok());
        assert!(lookup(&guard, "10.0.0.3", "h1.test").await.is_ok());
    }

    #[tokio::test]
    async fn a_client_with_no_foreign_redirect_holds_no_table() {
        let guard = guard("https://example.com/");
        guard.watch_hop(
            &url("https://example.com/a"),
            &[url("https://example.com/")],
        );
        assert!(lookup(&guard, "93.184.216.34", "example.com").await.is_ok());
        assert!(guard.watched.get().is_none());
    }

    #[tokio::test]
    async fn operator_added_hosts_are_trusted() {
        let mut hosts = hashbrown::HashSet::new();
        hosts.insert(CaseInsensitiveString::new("partner.corp.test"));
        let guard = Arc::new(RedirectGuard::with_options(
            Some(&url("https://example.com/")),
            [],
            None,
            false,
            Some(Arc::new(hosts)),
            false,
        ));
        let from = [url("https://example.com/")];
        guard.watch_hop(&url("https://Partner.corp.test/"), &from);
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 0);
        assert!(lookup(&guard, "10.0.0.4", "partner.corp.test")
            .await
            .is_ok());
        // A wildcard is not a name: other hosts are still checked.
        let mut any = hashbrown::HashSet::new();
        any.insert(CaseInsensitiveString::new("*"));
        let guard = Arc::new(RedirectGuard::with_options(
            Some(&url("https://example.com/")),
            [],
            None,
            false,
            Some(Arc::new(any)),
            false,
        ));
        guard.watch_hop(&url("https://evil.test/"), &from);
        assert!(lookup(&guard, "10.0.0.4", "evil.test").await.is_err());
    }

    #[tokio::test]
    async fn a_mixed_answer_for_the_start_host_keeps_the_guard_on() {
        struct Mixed;
        impl Resolve for Mixed {
            fn resolve(&self, _name: Name) -> Resolving {
                Box::pin(async move {
                    let addrs: Addrs = Box::new(
                        ["93.184.216.34:0", "10.0.0.1:0"]
                            .into_iter()
                            .map(|a| a.parse().unwrap()),
                    );
                    Ok(addrs)
                })
            }
        }
        let guard = guard("https://example.com/");
        let resolver = GuardedResolver::new(guard.clone(), Some(Arc::new(Mixed)));
        let seen = resolver
            .resolve(Name::from_str("example.com").unwrap())
            .await
            .unwrap()
            .count();
        // The start host keeps every address it has.
        assert_eq!(seen, 2);
        assert!(!guard.is_off());
        guard.watch_hop(&url("https://evil.test/"), &[url("https://example.com/")]);
        assert!(lookup(&guard, "169.254.169.254", "evil.test")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_start_url_with_a_port_keeps_its_scope_trusted() {
        let seed = "https://www.example.com:8443/";
        let scope = crate::page::get_page_selectors(seed, true, false);
        let guard = Arc::new(RedirectGuard::new(Some(&url(seed)), [], Some(scope), false));
        guard.watch_hop(&url("https://intranet.example.com:8443/"), &[url(seed)]);
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 0);
        guard.watch_hop(&url("https://evil.test:8443/"), &[url(seed)]);
        assert_eq!(guard.watched_len.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn refuse_all_checks_names_no_redirect_named() {
        let strict = |proxies: &[&'static str], proxied: bool| {
            Arc::new(
                RedirectGuard::with_options(
                    Some(&url("http://intranet.corp.test/")),
                    proxies.iter().copied(),
                    None,
                    true,
                    None,
                    proxied,
                )
                .refuse_all(),
            )
        };

        let guard = strict(&[], false);
        // No hop was recorded, and the start host is not exempt.
        assert!(lookup(&guard, "10.0.0.5", "anything.test").await.is_err());
        assert!(lookup(&guard, "10.0.0.5", "intranet.corp.test")
            .await
            .is_err());
        assert!(!guard.is_off());
        // A public address resolves as before.
        assert_eq!(
            lookup(&guard, "93.184.216.34", "example.com").await,
            Ok(vec!["93.184.216.34".parse().unwrap()])
        );

        // A proxy host resolves wherever the operator put it, and a
        // proxied client resolves nothing else.
        let guard = strict(&["http://proxy.corp.test:8080"], false);
        assert!(lookup(&guard, "10.0.0.5", "proxy.corp.test").await.is_ok());
        let guard = strict(&["http://proxy.corp.test:8080"], true);
        assert!(lookup(&guard, "10.0.0.5", "other-proxy.corp.test")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn refusals_are_counted() {
        let before = blocked_lookups_total();
        let guard = guard("https://example.com/");
        guard.watch_hop(&url("https://evil.test/"), &[url("https://example.com/")]);
        assert!(lookup(&guard, "127.0.0.1", "evil.test").await.is_err());
        assert!(blocked_lookups_total() > before);
    }

    #[tokio::test]
    async fn mixed_answers_keep_only_public_addresses() {
        struct Mixed;
        impl Resolve for Mixed {
            fn resolve(&self, _name: Name) -> Resolving {
                Box::pin(async move {
                    let addrs: Addrs = Box::new(
                        ["10.0.0.1:0", "93.184.216.34:0", "127.0.0.1:0"]
                            .into_iter()
                            .map(|a| a.parse().unwrap()),
                    );
                    Ok(addrs)
                })
            }
        }
        let guard = guard("https://example.com/");
        guard.watch_hop(&url("https://other.test/"), &[url("https://example.com/")]);
        let resolver = GuardedResolver::new(guard, Some(Arc::new(Mixed)));
        let addrs: Vec<SocketAddr> = resolver
            .resolve(Name::from_str("other.test").unwrap())
            .await
            .unwrap()
            .collect();
        assert_eq!(addrs, vec!["93.184.216.34:0".parse().unwrap()]);
    }
}
