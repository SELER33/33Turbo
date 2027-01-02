//! Short-lived DNS cache with round-robin dispersion, failure penalties,
//! and IPv4/IPv6 latency preference across multiple CDN IPs.
//! Preserves full fallback lists and enforces public-only IP filtering when required.
use crate::security::{lock_or_recover, public_ip};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const DNS_CACHE_MAX_ENTRIES: usize = 128;
const PENALTY_TTL: Duration = Duration::from_secs(120);
const PENALTY_MAX_ENTRIES: usize = 256;

#[derive(Clone)]
struct CacheEntry {
    v4: Vec<SocketAddr>,
    v6: Vec<SocketAddr>,
    expires_at: Instant,
    cursor: usize,
    v6_preferred: bool,
    last_v4_ms: Option<u64>,
    last_v6_ms: Option<u64>,
}

type DnsCache = Mutex<HashMap<(bool, String), CacheEntry>>;
type PenaltyMap = Mutex<HashMap<(bool, String, IpAddr), Instant>>;

fn cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn penalties() -> &'static PenaltyMap {
    static PENALTIES: OnceLock<PenaltyMap> = OnceLock::new();
    PENALTIES.get_or_init(Default::default)
}

fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .host_str()
        .map(|h| h.trim_matches(&['[', ']'][..]).to_ascii_lowercase())
}

fn rotate_slice(addrs: &[SocketAddr], step: usize, out: &mut Vec<SocketAddr>) {
    if addrs.is_empty() {
        return;
    }
    let off = step % addrs.len();
    out.extend_from_slice(&addrs[off..]);
    out.extend_from_slice(&addrs[..off]);
}

fn order_addrs(
    v4: &[SocketAddr],
    v6: &[SocketAddr],
    step: usize,
    v6_preferred: bool,
    penalized: &HashSet<IpAddr>,
) -> Vec<SocketAddr> {
    let mut v4_ok = Vec::with_capacity(v4.len());
    let mut v4_bad = Vec::new();
    for &a in v4 {
        if penalized.contains(&a.ip()) {
            v4_bad.push(a);
        } else {
            v4_ok.push(a);
        }
    }
    let mut v6_ok = Vec::with_capacity(v6.len());
    let mut v6_bad = Vec::new();
    for &a in v6 {
        if penalized.contains(&a.ip()) {
            v6_bad.push(a);
        } else {
            v6_ok.push(a);
        }
    }
    let mut out = Vec::with_capacity(v4.len() + v6.len());
    if v6_preferred {
        rotate_slice(&v6_ok, step, &mut out);
        rotate_slice(&v4_ok, step, &mut out);
        rotate_slice(&v6_bad, step, &mut out);
        rotate_slice(&v4_bad, step, &mut out);
    } else {
        rotate_slice(&v4_ok, step, &mut out);
        rotate_slice(&v6_ok, step, &mut out);
        rotate_slice(&v4_bad, step, &mut out);
        rotate_slice(&v6_bad, step, &mut out);
    }
    out
}

fn active_penalized_ips(public_only: bool, host: &str, now: Instant) -> HashSet<IpAddr> {
    let mut pmap = lock_or_recover(penalties());
    pmap.retain(|_, until| now < *until);
    pmap.iter()
        .filter(|((p, h, _), _)| *p == public_only && h == host)
        .map(|((_, _, ip), _)| *ip)
        .collect()
}

pub(super) fn invalidate_host(url: &str, public_only: bool) {
    let Some(host) = url_host(url) else {
        return;
    };
    lock_or_recover(cache()).remove(&(public_only, host));
}

pub(super) fn penalize_host(url: &str, public_only: bool) {
    let Some(host) = url_host(url) else {
        return;
    };
    let ips: Vec<IpAddr> = {
        let map = lock_or_recover(cache());
        map.get(&(public_only, host.clone()))
            .map(|e| e.v4.iter().chain(e.v6.iter()).map(|a| a.ip()).collect())
            .unwrap_or_default()
    };
    if ips.is_empty() {
        return;
    }
    let now = Instant::now();
    let until = now + PENALTY_TTL;
    let mut pmap = lock_or_recover(penalties());
    if pmap.len() >= PENALTY_MAX_ENTRIES {
        pmap.retain(|_, exp| now < *exp);
        if pmap.len() >= PENALTY_MAX_ENTRIES {
            pmap.clear();
        }
    }
    for ip in ips {
        pmap.insert((public_only, host.clone(), ip), until);
    }
}

pub(super) fn note_connect_ok(url: &str, public_only: bool, ip: IpAddr, connect_ms: u64) {
    let Some(host) = url_host(url) else {
        return;
    };
    lock_or_recover(penalties()).remove(&(public_only, host.clone(), ip));
    let mut map = lock_or_recover(cache());
    if let Some(entry) = map.get_mut(&(public_only, host)) {
        if ip.is_ipv4() {
            entry.last_v4_ms = Some(match entry.last_v4_ms {
                Some(prev) => prev.saturating_mul(7) / 10 + connect_ms.saturating_mul(3) / 10,
                None => connect_ms,
            });
        } else {
            entry.last_v6_ms = Some(match entry.last_v6_ms {
                Some(prev) => prev.saturating_mul(7) / 10 + connect_ms.saturating_mul(3) / 10,
                None => connect_ms,
            });
        }
        entry.v6_preferred = matches!(
            (entry.last_v4_ms, entry.last_v6_ms),
            (Some(v4), Some(v6)) if v6 + 15 < v4
        );
    }
}

pub(super) struct SmartDnsResolver {
    public_only: bool,
}

impl SmartDnsResolver {
    pub(super) fn new(public_only: bool) -> Self {
        Self { public_only }
    }
}

impl Resolve for SmartDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let public_only = self.public_only;
        Box::pin(async move {
            let host = name.as_str().to_ascii_lowercase();
            let key = (public_only, host.clone());
            let now = Instant::now();
            let penalized = active_penalized_ips(public_only, &host, now);

            {
                let mut map = lock_or_recover(cache());
                if let Some(entry) = map.get_mut(&key) {
                    if now < entry.expires_at {
                        let step = entry.cursor;
                        entry.cursor = entry.cursor.wrapping_add(1);
                        let ordered = order_addrs(
                            &entry.v4,
                            &entry.v6,
                            step,
                            entry.v6_preferred,
                            &penalized,
                        );
                        return Ok(Box::new(ordered.into_iter()) as Addrs);
                    }
                    map.remove(&key);
                }
            }

            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .collect();
            if addresses.is_empty() {
                return Err("DNS returned no addresses".into());
            }
            if public_only && addresses.iter().any(|a| !public_ip(a.ip())) {
                return Err("Only public internet addresses are allowed".into());
            }

            let mut v4 = Vec::new();
            let mut v6 = Vec::new();
            for addr in addresses {
                if addr.is_ipv4() {
                    v4.push(addr);
                } else {
                    v6.push(addr);
                }
            }

            let ordered = {
                let mut map = lock_or_recover(cache());
                if map.len() >= DNS_CACHE_MAX_ENTRIES {
                    map.retain(|_, v| now < v.expires_at);
                    if map.len() >= DNS_CACHE_MAX_ENTRIES {
                        map.clear();
                    }
                }
                let out = order_addrs(&v4, &v6, 0, false, &penalized);
                map.insert(
                    key,
                    CacheEntry {
                        v4,
                        v6,
                        expires_at: now + DNS_CACHE_TTL,
                        cursor: 1,
                        v6_preferred: false,
                        last_v4_ms: None,
                        last_v6_ms: None,
                    },
                );
                out
            };

            Ok(Box::new(ordered.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn rotates_ipv4_and_ipv6_while_preserving_fallback_and_v4_first() {
        let v4: Vec<SocketAddr> = ["1.1.1.1:0", "1.1.1.2:0", "1.1.1.3:0"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let v6: Vec<SocketAddr> = ["[2001:db8::1]:0", "[2001:db8::2]:0"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let empty = HashSet::new();

        let r0 = order_addrs(&v4, &v6, 0, false, &empty);
        let r1 = order_addrs(&v4, &v6, 1, false, &empty);
        let r2 = order_addrs(&v4, &v6, 2, false, &empty);

        assert_eq!(r0.len(), 5);
        assert_eq!(r0[0], v4[0]);
        assert_eq!(r1[0], v4[1]);
        assert_eq!(r2[0], v4[2]);
        assert!(r1[..3].iter().all(|a| a.is_ipv4()));
        assert_eq!(r1[3], v6[1]);
        assert_eq!(r1[4], v6[0]);
    }

    #[test]
    fn deprioritizes_penalized_ips_and_prefers_faster_ipv6() {
        let url = "https://dns-score-test.example/file.bin";
        let v4_a: SocketAddr = "1.1.1.10:0".parse().unwrap();
        let v4_b: SocketAddr = "1.1.1.20:0".parse().unwrap();
        let v6_a: SocketAddr = "[2001:db8::10]:0".parse().unwrap();

        {
            let mut map = lock_or_recover(cache());
            map.insert(
                (true, "dns-score-test.example".into()),
                CacheEntry {
                    v4: vec![v4_a, v4_b],
                    v6: vec![v6_a],
                    expires_at: Instant::now() + DNS_CACHE_TTL,
                    cursor: 0,
                    v6_preferred: false,
                    last_v4_ms: None,
                    last_v6_ms: None,
                },
            );
        }

        // Faster IPv6 (>15ms lower) flips preference to IPv6-first
        note_connect_ok(url, true, v4_a.ip(), 90);
        note_connect_ok(url, true, v6_a.ip(), 50);
        let pref = lock_or_recover(cache())
            .get(&(true, "dns-score-test.example".into()))
            .unwrap()
            .v6_preferred;
        assert!(pref, "v6 40ms faster than v4 should flip v6_preferred");

        let mut bad = HashSet::new();
        bad.insert(v4_a.ip());
        let ordered = order_addrs(&[v4_a, v4_b], &[v6_a], 0, pref, &bad);
        assert_eq!(ordered[0], v6_a);
        assert_eq!(ordered[1], v4_b);
        assert_eq!(ordered[2], v4_a, "penalized IP stays last as fallback");

        // Penalizing and invalidating clears cache entry
        penalize_host(url, true);
        let p = active_penalized_ips(true, "dns-score-test.example", Instant::now());
        assert!(p.contains(&v4_b.ip()));
        invalidate_host(url, true);
        assert!(!lock_or_recover(cache()).contains_key(&(true, "dns-score-test.example".into())));

        // Clean up global penalty entries for this synthetic host
        lock_or_recover(penalties()).retain(|(_, h, _), _| h != "dns-score-test.example");
    }

    #[tokio::test]
    async fn public_only_rejects_loopback() {
        let resolver = SmartDnsResolver::new(true);
        let name = Name::from_str("localhost").unwrap();
        let err = resolver.resolve(name).await;
        assert!(err.is_err(), "public_only resolver must reject localhost");
    }
}
