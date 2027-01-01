//! Short-lived DNS cache with round-robin dispersion across multiple CDN IPs.
//! Preserves full fallback lists and enforces public-only IP filtering when required.
use crate::security::{lock_or_recover, public_ip};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const DNS_CACHE_MAX_ENTRIES: usize = 128;

#[derive(Clone)]
struct CacheEntry {
    v4: Vec<SocketAddr>,
    v6: Vec<SocketAddr>,
    expires_at: Instant,
    cursor: usize,
}

type DnsCache = Mutex<HashMap<(bool, String), CacheEntry>>;

fn cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn rotate_addrs(v4: &[SocketAddr], v6: &[SocketAddr], step: usize) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(v4.len() + v6.len());
    if !v4.is_empty() {
        let off = step % v4.len();
        out.extend_from_slice(&v4[off..]);
        out.extend_from_slice(&v4[..off]);
    }
    if !v6.is_empty() {
        let off = step % v6.len();
        out.extend_from_slice(&v6[off..]);
        out.extend_from_slice(&v6[..off]);
    }
    out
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

            {
                let mut map = lock_or_recover(cache());
                if let Some(entry) = map.get_mut(&key) {
                    if now < entry.expires_at {
                        let step = entry.cursor;
                        entry.cursor = entry.cursor.wrapping_add(1);
                        let rotated = rotate_addrs(&entry.v4, &entry.v6, step);
                        return Ok(Box::new(rotated.into_iter()) as Addrs);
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

            let rotated = {
                let mut map = lock_or_recover(cache());
                if map.len() >= DNS_CACHE_MAX_ENTRIES {
                    map.retain(|_, v| now < v.expires_at);
                    if map.len() >= DNS_CACHE_MAX_ENTRIES {
                        map.clear();
                    }
                }
                let out = rotate_addrs(&v4, &v6, 0);
                map.insert(
                    key,
                    CacheEntry {
                        v4,
                        v6,
                        expires_at: now + DNS_CACHE_TTL,
                        cursor: 1,
                    },
                );
                out
            };

            Ok(Box::new(rotated.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn rotates_ipv4_and_ipv6_while_preserving_fallback_and_v4_first() {
        let v4: Vec<SocketAddr> = [
            "1.1.1.1:0",
            "1.1.1.2:0",
            "1.1.1.3:0",
        ]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
        let v6: Vec<SocketAddr> = ["[2001:db8::1]:0", "[2001:db8::2]:0"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();

        let r0 = rotate_addrs(&v4, &v6, 0);
        let r1 = rotate_addrs(&v4, &v6, 1);
        let r2 = rotate_addrs(&v4, &v6, 2);

        assert_eq!(r0.len(), 5);
        assert_eq!(r0[0], v4[0]);
        assert_eq!(r1[0], v4[1]);
        assert_eq!(r2[0], v4[2]);
        assert!(r1[..3].iter().all(|a| a.is_ipv4()));
        assert_eq!(r1[3], v6[1]);
        assert_eq!(r1[4], v6[0]);
    }

    #[tokio::test]
    async fn public_only_rejects_loopback() {
        let resolver = SmartDnsResolver::new(true);
        let name = Name::from_str("localhost").unwrap();
        let err = resolver.resolve(name).await;
        assert!(err.is_err(), "public_only resolver must reject localhost");
    }
}
