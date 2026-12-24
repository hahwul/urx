//! Whole-store inspection and maintenance, behind `urx cache …`.
//!
//! [`CacheAdmin`] is deliberately a second trait rather than five more methods
//! on [`CacheBackend`](super::CacheBackend). The scan path only ever addresses
//! one entry at a time by key; these operations sweep the entire store. Keeping
//! them apart means a backend that exists only to serve a scan — including the
//! in-memory ones the tests build — doesn't have to grow methods it never
//! calls.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};

/// Validate the same JSON as `Vec<String>` without retaining the strings.
/// Serde borrows unescaped strings directly from the current payload.
pub(super) struct UrlCount(pub usize);

impl<'de> serde::Deserialize<'de> for UrlCount {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::{SeqAccess, Visitor};

        struct Count;
        impl<'de> Visitor<'de> for Count {
            type Value = usize;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array of strings")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
                // The reader's scratch buffer already holds decoded escapes.
                // Validate the type without making an owned copy of each string.
                struct Item;
                impl<'de> serde::Deserialize<'de> for Item {
                    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                        de.deserialize_str(serde::de::IgnoredAny).map(|_| Item)
                    }
                }

                let mut count = 0;
                while seq.next_element::<Item>()?.is_some() {
                    count += 1;
                }
                Ok(count)
            }
        }

        de.deserialize_seq(Count).map(Self)
    }
}

/// One stored entry, reduced to the three facts every report is derived from.
#[derive(Debug, Clone)]
pub struct EntryMeta {
    pub domain: String,
    /// How many URLs this entry holds.
    pub url_count: usize,
    /// When the scan that produced the entry finished.
    pub timestamp: DateTime<Utc>,
}

/// A report consumes one entry at a time. SQLite moves the accumulator
/// into its blocking task and returns only the finished state.
pub trait Report: Send + 'static {
    /// Backends may set `EntryMeta::url_count` to zero when this is false.
    const COUNT_URLS: bool = false;

    /// Apply this pattern to metadata before reading any matching payloads.
    fn domain_pattern(&self) -> Option<&str> {
        None
    }

    fn record(&mut self, entry: EntryMeta);

    /// SQLite can delete a row by domain even if its timestamp is malformed.
    /// Stats and list continue to ignore those rows.
    fn record_undated(&mut self, _domain: String) {}
}

#[cfg(test)]
impl Report for Vec<EntryMeta> {
    const COUNT_URLS: bool = true;

    fn record(&mut self, entry: EntryMeta) {
        self.push(entry);
    }
}

/// The whole-store operations `urx cache` needs from a backend.
#[async_trait]
pub trait CacheAdmin: Send + Sync {
    /// `sqlite` or `redis`, as `--cache-type` spells it.
    fn backend_name(&self) -> &'static str;

    /// Where the data lives, safe to print (any Redis password is redacted).
    fn location(&self) -> String;

    /// Feed matching entries to a report. The order is backend-specific.
    async fn inspect<R: Report>(&self, report: R) -> Result<R>
    where
        Self: Sized;

    #[cfg(test)]
    async fn entries(&self) -> Result<Vec<EntryMeta>>
    where
        Self: Sized,
    {
        self.inspect(Vec::new()).await
    }

    /// Bytes the cache occupies, or `None` when the backend can't say.
    async fn size_bytes(&self) -> Result<Option<u64>>;

    /// Delete entries older than `ttl_seconds`, sparing `--incremental`
    /// baselines when `keep_baselines` is set. Returns how many went.
    async fn delete_expired(&self, ttl_seconds: u64, keep_baselines: bool) -> Result<usize> {
        self.delete_expired_at(ttl_seconds, keep_baselines, Utc::now())
            .await
    }

    /// Use the same instant for counting and deleting, even on a long sweep.
    async fn delete_expired_at(
        &self,
        ttl_seconds: u64,
        keep_baselines: bool,
        now: DateTime<Utc>,
    ) -> Result<usize>;

    /// Delete every entry whose domain matches one of `patterns`
    /// (see [`domain_matches`]). Returns how many went.
    async fn delete_domains(&self, patterns: &[String]) -> Result<usize>;

    /// Delete everything. Returns how many entries went.
    async fn clear(&self) -> Result<usize>;
}

/// Stands in for a SQLite cache file that does not exist yet.
///
/// `SqliteCache::new` creates the parent directory and runs the schema
/// migration on open, so opening the store just to look at it would leave
/// behind the very database `urx cache stats` had just reported as empty.
/// Reporting through a backend that holds nothing keeps all five subcommands
/// on one code path instead of special-casing each.
pub struct MissingCache {
    pub location: String,
}

#[async_trait]
impl CacheAdmin for MissingCache {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    fn location(&self) -> String {
        format!("{} (does not exist yet)", self.location)
    }

    async fn inspect<R: Report>(&self, report: R) -> Result<R> {
        Ok(report)
    }

    async fn size_bytes(&self) -> Result<Option<u64>> {
        Ok(Some(0))
    }

    async fn delete_expired_at(
        &self,
        _ttl_seconds: u64,
        _keep_baselines: bool,
        _now: DateTime<Utc>,
    ) -> Result<usize> {
        Ok(0)
    }

    async fn delete_domains(&self, _patterns: &[String]) -> Result<usize> {
        Ok(0)
    }

    async fn clear(&self) -> Result<usize> {
        Ok(0)
    }
}

/// One domain's footprint in the cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainSummary {
    pub domain: String,
    /// Entries stored for this domain — one per distinct scan configuration
    /// (provider set + filters), so a domain scanned two ways has two.
    pub entries: usize,
    /// How many of those are past the TTL.
    pub expired_entries: usize,
    /// URLs stored, summed across this domain's entries. Two entries answer
    /// two different questions, so a URL present in both counts twice: this is
    /// "URLs stored", not "distinct URLs known".
    pub urls: usize,
    /// Timestamp of the newest entry.
    pub last_scan: DateTime<Utc>,
    /// Seconds until the newest entry expires; `None` once it already has.
    pub ttl_remaining: Option<i64>,
}

/// Store-wide summary, the payload of `urx cache stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    pub backend: String,
    pub location: String,
    /// The TTL the expiry columns were computed against (`--cache-ttl`).
    pub ttl_seconds: u64,
    pub entries: usize,
    pub domains: usize,
    pub urls: usize,
    pub expired_entries: usize,
    pub oldest: Option<DateTime<Utc>>,
    pub newest: Option<DateTime<Utc>>,
    /// SQLite: the database file. Redis: the bytes of the stored values.
    pub size_bytes: Option<u64>,
}

/// Whether an entry written at `timestamp` is past `ttl_seconds`.
///
/// A negative age — the entry was written by a machine whose clock is ahead,
/// or this one's went backwards — is not expiry: an entry dated in the future
/// is early. Casting the age straight to `u64` once wrapped it to ~1.8e19
/// seconds, so any such entry looked ancient and was deleted on sight.
pub fn is_expired(timestamp: DateTime<Utc>, ttl_seconds: u64) -> bool {
    ttl_remaining(timestamp, ttl_seconds).is_none()
}

/// Seconds left before an entry written at `timestamp` expires, or `None` when
/// it already has.
///
/// `--cache-ttl` is an unvalidated `u64`, so the subtraction saturates rather
/// than wrapping — so a huge TTL reads as "never expire".
pub fn ttl_remaining(timestamp: DateTime<Utc>, ttl_seconds: u64) -> Option<i64> {
    ttl_remaining_at(timestamp, ttl_seconds, Utc::now())
}

/// Evaluate the entire report at one instant, even across TTL boundaries.
pub(super) fn ttl_remaining_at(
    timestamp: DateTime<Utc>,
    ttl_seconds: u64,
    now: DateTime<Utc>,
) -> Option<i64> {
    let ttl = ttl_seconds.min(i64::MAX as u64) as i64;
    let elapsed = now.signed_duration_since(timestamp).num_seconds();
    let left = ttl.saturating_sub(elapsed);
    (left > 0).then_some(left)
}

/// Case-insensitive domain match. `*` is a wildcard standing for any run of
/// characters; a pattern without one has to equal the domain exactly.
///
/// Exact-by-default is deliberate, because the same matcher backs the
/// destructive `urx cache drop`: a substring rule would let
/// `drop example.com` also take out `notexample.com`. Ask for the loose match
/// explicitly with `*example.com*`, or for subdomains with `*.example.com`.
///
/// A path-scoped scan is cached under `host/path`; its host alone matches too,
/// so `drop example.com` also removes `example.com/shop`.
pub fn domain_matches(pattern: &str, domain: &str) -> bool {
    glob_matches(pattern, domain)
        || domain
            .split_once('/')
            .is_some_and(|(host, _)| glob_matches(pattern, host))
}

fn glob_matches(pattern: &str, domain: &str) -> bool {
    if !pattern.contains('*') {
        return if domain.is_ascii() && pattern.is_ascii() {
            pattern.eq_ignore_ascii_case(domain)
        } else {
            pattern.to_lowercase() == domain.to_lowercase()
        };
    }

    // Strip both anchors before searching for the middle segments, so
    // the prefix and suffix cannot consume the same characters.
    let pattern = pattern.to_lowercase();
    let domain = domain.to_lowercase();
    let mut parts = pattern.split('*');
    let Some(mut rest) = domain
        .strip_prefix(parts.next().unwrap())
        .and_then(|tail| tail.strip_suffix(parts.next_back().unwrap()))
    else {
        return false;
    };
    for part in parts.filter(|p| !p.is_empty()) {
        let Some((_, tail)) = rest.split_once(part) else {
            return false;
        };
        rest = tail;
    }
    true
}

/// Retain one aggregate per matching domain, even when the cache holds
/// many configurations for the same domain.
pub struct DomainList {
    now: DateTime<Utc>,
    ttl_seconds: u64,
    pattern: Option<String>,
    // Only move indices when the map grows. The rows are already in the
    // vector that will be sorted and printed.
    positions: HashMap<Box<str>, usize>,
    rows: Vec<DomainSummary>,
}

impl DomainList {
    pub fn new(ttl_seconds: u64, pattern: Option<String>) -> Self {
        Self {
            now: Utc::now(),
            ttl_seconds,
            pattern: pattern.filter(|p| p != "*"),
            positions: HashMap::new(),
            rows: Vec::new(),
        }
    }

    pub fn finish(self) -> Vec<DomainSummary> {
        let mut rows = self.rows;
        drop(self.positions);
        rows.sort_unstable_by(|a, b| {
            b.last_scan
                .cmp(&a.last_scan)
                .then_with(|| a.domain.cmp(&b.domain))
        });
        rows
    }
}

impl Report for DomainList {
    const COUNT_URLS: bool = true;

    fn domain_pattern(&self) -> Option<&str> {
        self.pattern.as_deref()
    }

    fn record(&mut self, entry: EntryMeta) {
        let remaining = ttl_remaining_at(entry.timestamp, self.ttl_seconds, self.now);
        let index = self
            .positions
            .entry(entry.domain.into_boxed_str())
            .or_insert_with_key(|domain| {
                let idx = self.rows.len();
                self.rows.push(DomainSummary {
                    domain: domain.to_string(),
                    entries: 0,
                    expired_entries: 0,
                    urls: 0,
                    last_scan: entry.timestamp,
                    ttl_remaining: remaining,
                });
                idx
            });
        let row = &mut self.rows[*index];
        row.entries += 1;
        row.expired_entries += usize::from(remaining.is_none());
        row.urls += entry.url_count;
        if entry.timestamp > row.last_scan {
            row.last_scan = entry.timestamp;
            row.ttl_remaining = remaining;
        }
    }
}

pub struct Stats {
    now: DateTime<Utc>,
    domains: BTreeSet<Box<str>>,
    totals: CacheStats,
}

impl Stats {
    pub fn new(ttl_seconds: u64, backend: &str, location: String) -> Self {
        Self {
            now: Utc::now(),
            domains: BTreeSet::new(),
            totals: CacheStats {
                backend: backend.into(),
                location,
                ttl_seconds,
                entries: 0,
                domains: 0,
                urls: 0,
                expired_entries: 0,
                oldest: None,
                newest: None,
                size_bytes: None,
            },
        }
    }

    pub fn finish(mut self, size_bytes: Option<u64>) -> CacheStats {
        self.totals.domains = self.domains.len();
        self.totals.size_bytes = size_bytes;
        self.totals
    }
}

impl Report for Stats {
    const COUNT_URLS: bool = true;

    fn record(&mut self, entry: EntryMeta) {
        self.domains.insert(entry.domain.into_boxed_str());
        let totals = &mut self.totals;
        totals.entries += 1;
        totals.urls += entry.url_count;
        totals.expired_entries +=
            usize::from(ttl_remaining_at(entry.timestamp, totals.ttl_seconds, self.now).is_none());
        totals.oldest = Some(
            totals
                .oldest
                .map_or(entry.timestamp, |t| t.min(entry.timestamp)),
        );
        totals.newest = totals.newest.max(Some(entry.timestamp));
    }
}

#[cfg(test)]
pub fn summarize_domains(
    entries: &[EntryMeta],
    ttl_seconds: u64,
    pattern: Option<&str>,
) -> Vec<DomainSummary> {
    let mut list = DomainList::new(ttl_seconds, pattern.map(String::from));
    for entry in entries {
        if list
            .domain_pattern()
            .is_none_or(|p| domain_matches(p, &entry.domain))
        {
            list.record(entry.clone());
        }
    }
    list.finish()
}

#[cfg(test)]
pub fn summarize_stats(
    entries: &[EntryMeta],
    ttl_seconds: u64,
    backend: &str,
    location: String,
    size_bytes: Option<u64>,
) -> CacheStats {
    let mut stats = Stats::new(ttl_seconds, backend, location);
    for entry in entries {
        stats.record(entry.clone());
    }
    stats.finish(size_bytes)
}

/// Strip the password out of a Redis URL before it is printed.
///
/// `--redis-url` routinely carries credentials (`redis://user:pw@host`) and
/// `urx cache stats` echoes the location back — including into `-f json`, which
/// people redirect into files and paste into issues.
///
/// Only the Redis backend calls this, but it stays compiled (and tested)
/// without the `redis-cache` feature: a credential-leak guard that only exists
/// in one build configuration is one nobody notices breaking.
#[cfg_attr(not(feature = "redis-cache"), allow(dead_code))]
pub fn redact_redis_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // Only the authority section can hold credentials; a `@` after the first
    // `/` (or `?`) belongs to the path.
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let authority = match authority.rsplit_once('@') {
        None => authority.to_string(),
        Some((userinfo, host)) => match userinfo.split_once(':').map_or(userinfo, |(u, _)| u) {
            "" => format!("***@{host}"),
            user => format!("{user}:***@{host}"),
        },
    };
    // redis-rs also takes the password as a query parameter, which is the
    // only way to give one on a `redis+unix://` socket URL.
    let tail = match tail.split_once('?') {
        None => tail.to_string(),
        Some((path, query)) => {
            let query: Vec<&str> = query
                .split('&')
                .map(|pair| {
                    // redis-rs decodes query keys before looking up `pass`.
                    if url::form_urlencoded::parse(pair.as_bytes()).any(|(name, _)| name == "pass")
                    {
                        "pass=***"
                    } else {
                        pair
                    }
                })
                .collect();
            format!("{path}?{}", query.join("&"))
        }
    };
    format!("{scheme}://{authority}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(domain: &str, url_count: usize, age_secs: i64) -> EntryMeta {
        EntryMeta {
            domain: domain.to_string(),
            url_count,
            timestamp: Utc::now() - chrono::Duration::seconds(age_secs),
        }
    }

    #[tokio::test]
    async fn a_cache_that_does_not_exist_reports_empty_rather_than_being_created() {
        let missing = MissingCache {
            location: "/nonexistent/cache.db".to_string(),
        };
        assert!(missing.entries().await.unwrap().is_empty());
        assert_eq!(missing.size_bytes().await.unwrap(), Some(0));
        assert_eq!(missing.delete_expired(3600, false).await.unwrap(), 0);
        assert_eq!(
            missing
                .delete_domains(&["x.test".to_string()])
                .await
                .unwrap(),
            0
        );
        assert_eq!(missing.clear().await.unwrap(), 0);
        assert!(missing.location().contains("does not exist yet"));
        // Still a sqlite cache, so the report reads the same as a real one.
        assert_eq!(missing.backend_name(), "sqlite");
    }

    #[test]
    fn exact_match_is_the_default_so_drop_cannot_over_reach() {
        assert!(domain_matches("example.com", "example.com"));
        assert!(domain_matches("EXAMPLE.com", "example.COM"));
        // The cases a substring rule would have wrongly deleted.
        assert!(!domain_matches("example.com", "notexample.com"));
        assert!(!domain_matches("example.com", "example.com.evil.test"));
        assert!(!domain_matches("example.com", "api.example.com"));
        // A path-scoped entry belongs to its host.
        assert!(domain_matches("example.com", "example.com/shop"));
        assert!(domain_matches("*example.com", "example.com/shop"));
        assert!(domain_matches("example.com/shop", "example.com/shop"));
        assert!(!domain_matches("example.com/shop", "example.com"));
        assert!(!domain_matches("example.com", "notexample.com/shop"));
    }

    #[test]
    fn wildcards_anchor_at_both_ends() {
        assert!(domain_matches("*.example.com", "api.example.com"));
        assert!(domain_matches("*.example.com", "a.b.example.com"));
        assert!(!domain_matches("*.example.com", "example.com"));
        assert!(!domain_matches("*.example.com", "api.example.com.evil"));

        assert!(domain_matches("example.*", "example.com"));
        assert!(domain_matches("example.*", "example.org"));
        assert!(!domain_matches("example.*", "www.example.com"));

        assert!(domain_matches("*example*", "notexample.com"));
        assert!(domain_matches("*", "anything.test"));
        assert!(domain_matches("a*b*c", "azzbzzc"));
        assert!(!domain_matches("a*b*c", "azzczzb"));
        // A wildcard must not let the tail overlap what the head consumed.
        assert!(domain_matches("ab*ab", "abab"));
        assert!(!domain_matches("ab*ab", "aba"));
        assert!(!domain_matches("a*b*c", "ac"));
        assert!(domain_matches("Ä.TEST", "ä.test/path"));
        assert!(domain_matches("Ä**b*c*", "äbc/path"));
        assert!(!domain_matches("*abc*bc", "abc"));
    }

    #[test]
    fn ttl_remaining_counts_down_and_reports_expiry_as_none() {
        let fresh = Utc::now() - chrono::Duration::seconds(10);
        let left = ttl_remaining(fresh, 3600).expect("fresh entry has time left");
        assert!((3585..=3591).contains(&left), "{left}");
        assert!(!is_expired(fresh, 3600));

        let stale = Utc::now() - chrono::Duration::seconds(7200);
        assert_eq!(ttl_remaining(stale, 3600), None);
        assert!(is_expired(stale, 3600));
    }

    #[test]
    fn a_future_timestamp_is_early_not_expired() {
        // Matches CacheEntry::is_expired: an entry written by a machine whose
        // clock runs ahead must not be reported as ancient (and pruned).
        let future = Utc::now() + chrono::Duration::minutes(5);
        assert!(!is_expired(future, 3600));
        assert!(ttl_remaining(future, 3600).unwrap() > 3600);
    }

    #[test]
    fn a_huge_ttl_saturates_instead_of_wrapping_into_expiry() {
        // `--cache-ttl` is an unvalidated u64; `u64 as i64` wraps negative and
        // would report every entry as long expired.
        let entry = Utc::now() - chrono::Duration::seconds(60);
        for ttl in [u64::MAX, u64::MAX / 2, i64::MAX as u64] {
            assert!(!is_expired(entry, ttl), "ttl={ttl}");
            assert!(ttl_remaining(entry, ttl).is_some(), "ttl={ttl}");
        }
        // A future-dated entry under a huge TTL must not overflow either.
        let future = Utc::now() + chrono::Duration::minutes(5);
        assert!(ttl_remaining(future, u64::MAX).is_some());
    }

    #[test]
    fn domains_are_rolled_up_newest_first() {
        let entries = vec![
            entry("old.test", 10, 7200),
            entry("fresh.test", 5, 60),
            entry("fresh.test", 7, 30),
        ];

        let rows = summarize_domains(&entries, 3600, None);
        assert_eq!(rows.len(), 2);

        assert_eq!(rows[0].domain, "fresh.test");
        assert_eq!(rows[0].entries, 2);
        assert_eq!(rows[0].urls, 12);
        assert_eq!(rows[0].expired_entries, 0);
        assert!(rows[0].ttl_remaining.unwrap() > 3500);

        assert_eq!(rows[1].domain, "old.test");
        assert_eq!(rows[1].expired_entries, 1);
        assert_eq!(rows[1].ttl_remaining, None);
    }

    #[test]
    fn a_domain_is_fresh_while_any_entry_is() {
        // One stale entry alongside a fresh one must not make the row read as
        // expired — the fresh entry is still being served.
        let entries = vec![entry("mixed.test", 1, 7200), entry("mixed.test", 2, 10)];
        let rows = summarize_domains(&entries, 3600, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].expired_entries, 1);
        assert!(rows[0].ttl_remaining.is_some());
    }

    #[test]
    fn list_pattern_filters_by_domain() {
        let entries = vec![
            entry("api.example.com", 1, 10),
            entry("example.com", 2, 20),
            entry("example.org", 3, 30),
        ];

        let names = |pat: &str| -> Vec<String> {
            summarize_domains(&entries, 3600, Some(pat))
                .into_iter()
                .map(|r| r.domain)
                .collect()
        };

        assert_eq!(names("example.com"), vec!["example.com"]);
        assert_eq!(names("*.example.com"), vec!["api.example.com"]);
        assert_eq!(names("example.*"), vec!["example.com", "example.org"]);
        assert!(names("absent.test").is_empty());
    }

    #[test]
    fn stats_count_entries_domains_urls_and_expiry() {
        let entries = vec![
            entry("a.test", 10, 7200),
            entry("a.test", 20, 60),
            entry("b.test", 5, 30),
        ];

        let stats = summarize_stats(&entries, 3600, "sqlite", "/tmp/cache.db".into(), Some(4096));

        assert_eq!(stats.entries, 3);
        assert_eq!(stats.domains, 2);
        assert_eq!(stats.urls, 35);
        assert_eq!(stats.expired_entries, 1);
        assert_eq!(stats.size_bytes, Some(4096));
        assert_eq!(stats.ttl_seconds, 3600);
        assert!(stats.oldest.unwrap() < stats.newest.unwrap());
    }

    #[test]
    fn stats_on_an_empty_cache_are_zeroed_not_absent() {
        let stats = summarize_stats(&[], 3600, "sqlite", "/tmp/cache.db".into(), Some(0));
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.domains, 0);
        assert_eq!(stats.urls, 0);
        assert_eq!(stats.oldest, None);
        assert_eq!(stats.newest, None);
    }

    #[test]
    fn redis_credentials_never_reach_the_output() {
        assert_eq!(
            redact_redis_url("redis://user:hunter2@cache.internal:6379/0"),
            "redis://user:***@cache.internal:6379/0"
        );
        // The password-only form Redis also accepts.
        assert_eq!(
            redact_redis_url("redis://:hunter2@cache.internal:6379"),
            "redis://***@cache.internal:6379"
        );
        assert_eq!(
            redact_redis_url("redis://127.0.0.1:6379"),
            "redis://127.0.0.1:6379"
        );
        assert_eq!(redact_redis_url("not a url"), "not a url");
        // A `@` in the path is not credentials.
        assert_eq!(
            redact_redis_url("redis://127.0.0.1:6379/a@b"),
            "redis://127.0.0.1:6379/a@b"
        );
        // A socket URL can only carry its password in the query.
        assert_eq!(
            redact_redis_url("redis+unix:///run/redis.sock?db=1&pass=hunter2"),
            "redis+unix:///run/redis.sock?db=1&pass=***"
        );
        assert_eq!(
            redact_redis_url("redis+unix:///run/redis.sock?db=1&%70ass=hunter2&user=worker"),
            "redis+unix:///run/redis.sock?db=1&pass=***&user=worker"
        );
    }
}
