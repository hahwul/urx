use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::admin::{domain_matches, ttl_remaining_at, CacheAdmin, EntryMeta, Report, UrlCount};
use super::types::{CacheBackend, CacheEntry, CacheKey};

/// Validate the full cache entry while counting strings in place.
fn count_payload_urls(json: &str) -> usize {
    serde_json::from_str::<CacheEntry<UrlCount>>(json).map_or(0, |entry| entry.urls.0)
}

/// Redis-based cache implementation
/// This is only available when the "redis-cache" feature is enabled
pub struct RedisCache {
    client: redis::Client,
    /// Kept for `urx cache stats`, which reports where the cache lives. Printed
    /// only through `redact_redis_url`.
    url: String,
}

impl RedisCache {
    /// Create a new Redis cache
    pub async fn new(redis_url: &str) -> Result<Self> {
        let client = redis::Client::open(redis_url).context("Failed to create Redis client")?;

        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .context("Failed to connect to Redis")?;

        redis::cmd("PING")
            .query_async::<()>(&mut conn)
            .await
            .context("Redis ping failed")?;

        Ok(Self {
            client,
            url: redis_url.to_string(),
        })
    }

    /// Generate a Redis key from a cache key
    fn redis_key(&self, key: &CacheKey) -> String {
        format!("urx:cache:{}", key)
    }

    /// Generate a Redis key for metadata
    fn redis_meta_key(&self, key: &CacheKey) -> String {
        format!("urx:meta:{}", key)
    }

    /// The deletion passes still check that the payload keys are readable
    /// before deleting anything. A Redis error must abort the sweep.
    async fn entries_with_keys(&self) -> Result<Vec<(String, EntryMeta, bool)>> {
        let mut entries = Vec::new();
        self.visit_entries(None, true, |key, entry, baseline| {
            entries.push((key, entry, baseline));
        })
        .await?;
        Ok(entries)
    }

    /// Visit one entry at a time. Only the metadata keys must be retained
    /// across cursor pages to deduplicate Redis SCAN results.
    async fn visit_entries(
        &self,
        pattern: Option<&str>,
        count_urls: bool,
        mut visit: impl FnMut(String, EntryMeta, bool) + Send,
    ) -> Result<()> {
        let mut conn = self.connect().await?;
        for meta_key in Self::scan_keys(&mut conn, "urx:meta:*").await? {
            let meta: Option<String> = redis::cmd("GET")
                .arg(&meta_key)
                .query_async(&mut conn)
                .await
                .context("Failed to get metadata from Redis")?;
            let Some(meta) = meta else {
                // Expired or deleted between the scan and the read.
                continue;
            };
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta) else {
                continue;
            };
            let (Some(domain), Some(timestamp)) = (
                meta["domain"].as_str(),
                meta["timestamp"]
                    .as_str()
                    .and_then(|t| t.parse::<DateTime<Utc>>().ok()),
            ) else {
                continue;
            };

            if pattern.is_some_and(|p| !domain_matches(p, domain)) {
                continue;
            }

            let url_count = if count_urls {
                let payload: Option<String> = redis::cmd("GET")
                    .arg(meta_key.replace("urx:meta:", "urx:cache:"))
                    .query_async(&mut conn)
                    .await
                    .context("Failed to get cache entry from Redis")?;
                payload.as_deref().map_or(0, count_payload_urls)
            } else {
                0
            };

            visit(
                meta_key,
                EntryMeta {
                    domain: domain.to_string(),
                    url_count,
                    timestamp,
                },
                meta["baseline"].as_bool().unwrap_or(false),
            );
        }
        Ok(())
    }

    async fn connect(&self) -> Result<redis::aio::MultiplexedConnection> {
        self.client
            .get_multiplexed_async_connection()
            .await
            .context("Failed to connect to Redis")
    }

    /// Every key matching `pattern`, collected with `SCAN` rather than `KEYS`.
    ///
    /// `KEYS` blocks the server for the whole sweep, which is tolerable inside
    /// a scan that touches one key but not for an admin command pointed at a
    /// shared cache holding every domain the team has ever scanned.
    async fn scan_keys(
        conn: &mut redis::aio::MultiplexedConnection,
        pattern: &str,
    ) -> Result<Vec<String>> {
        let mut cursor: u64 = 0;
        let mut keys = Vec::new();
        loop {
            let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(conn)
                .await
                .context("Failed to scan keys in Redis")?;
            keys.extend(batch);
            if next == 0 {
                break;
            }
            cursor = next;
        }
        // SCAN may hand back the same key twice across cursor iterations.
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// The cache/meta key pair for one entry, given either half.
    fn pair(meta_key: &str) -> (String, String) {
        (
            meta_key.replace("urx:meta:", "urx:cache:"),
            meta_key.to_string(),
        )
    }

    /// Delete the entries whose metadata keys are listed, returning how many
    /// entries actually went.
    async fn delete_meta_keys(
        conn: &mut redis::aio::MultiplexedConnection,
        meta_keys: &[String],
    ) -> Result<usize> {
        let mut deleted = 0usize;
        for meta_key in meta_keys {
            let (cache_key, meta_key) = Self::pair(meta_key);
            let removed: usize = redis::cmd("DEL")
                .arg(&cache_key)
                .arg(&meta_key)
                .query_async(conn)
                .await
                .context("Failed to delete entry from Redis")?;
            // DEL counts keys, and one entry is two of them; an entry whose
            // payload or metadata is already gone still counts as one entry.
            if removed > 0 {
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

#[async_trait]
impl CacheBackend for RedisCache {
    async fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>> {
        let mut conn = self.connect().await?;

        let redis_key = self.redis_key(key);
        let value: Option<String> = redis::cmd("GET")
            .arg(&redis_key)
            .query_async(&mut conn)
            .await
            .context("Failed to get value from Redis")?;

        match value {
            Some(json_str) => {
                let entry: CacheEntry =
                    serde_json::from_str(&json_str).context("Failed to deserialize cache entry")?;
                Ok(Some(entry))
            }
            None => Ok(None),
        }
    }

    async fn set(&self, key: &CacheKey, entry: &CacheEntry) -> Result<()> {
        let mut conn = self.connect().await?;

        let redis_key = self.redis_key(key);
        let json_str = serde_json::to_string(entry).context("Failed to serialize cache entry")?;

        let meta_key = self.redis_meta_key(key);
        let meta_data = serde_json::json!({
            "domain": key.domain,
            "providers": key.providers,
            "timestamp": entry.timestamp.to_rfc3339(),
            "baseline": entry.baseline
        });

        redis::cmd("MSET")
            .arg(&redis_key)
            .arg(&json_str)
            .arg(&meta_key)
            .arg(meta_data.to_string())
            .query_async::<()>(&mut conn)
            .await
            .context("Failed to store the cache entry and its metadata in Redis")?;

        Ok(())
    }

    async fn delete(&self, key: &CacheKey) -> Result<()> {
        let mut conn = self.connect().await?;

        let redis_key = self.redis_key(key);
        let meta_key = self.redis_meta_key(key);

        redis::cmd("DEL")
            .arg(&redis_key)
            .arg(&meta_key)
            .query_async::<()>(&mut conn)
            .await
            .context("Failed to delete from Redis")?;

        Ok(())
    }

    fn admin(&self) -> Option<&dyn CacheAdmin> {
        Some(self)
    }
}

#[async_trait]
impl CacheAdmin for RedisCache {
    fn backend_name(&self) -> &'static str {
        "redis"
    }

    fn location(&self) -> String {
        // `--redis-url` routinely carries a password and this string is printed
        // (and written into `-f json` output people paste into issues).
        super::admin::redact_redis_url(&self.url)
    }

    async fn inspect<R: Report>(&self, mut report: R) -> Result<R> {
        let pattern = report.domain_pattern().map(str::to_owned);
        self.visit_entries(pattern.as_deref(), R::COUNT_URLS, |_, entry, _| {
            report.record(entry)
        })
        .await?;
        Ok(report)
    }

    async fn size_bytes(&self) -> Result<Option<u64>> {
        // `MEMORY USAGE` is not available on every Redis-compatible server, so
        // this reports the bytes of the stored values instead — portable, and
        // the number that actually tracks what urx put there.
        let mut conn = self.connect().await?;
        let mut total = 0u64;
        for pattern in ["urx:cache:*", "urx:meta:*"] {
            for key in Self::scan_keys(&mut conn, pattern).await? {
                let len: u64 = redis::cmd("STRLEN")
                    .arg(&key)
                    .query_async(&mut conn)
                    .await
                    .context("Failed to measure a Redis value")?;
                total += len;
            }
        }
        Ok(Some(total))
    }

    async fn delete_expired_at(
        &self,
        ttl_seconds: u64,
        keep_baselines: bool,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let expired: Vec<String> = self
            .entries_with_keys()
            .await?
            .into_iter()
            .filter(|(_, entry, baseline)| {
                !(keep_baselines && *baseline)
                    && ttl_remaining_at(entry.timestamp, ttl_seconds, now).is_none()
            })
            .map(|(meta_key, _, _)| meta_key)
            .collect();

        let mut conn = self.connect().await?;
        Self::delete_meta_keys(&mut conn, &expired).await
    }

    async fn delete_domains(&self, patterns: &[String]) -> Result<usize> {
        let doomed: Vec<String> = self
            .entries_with_keys()
            .await?
            .into_iter()
            .filter(|(_, entry, _)| patterns.iter().any(|p| domain_matches(p, &entry.domain)))
            .map(|(meta_key, _, _)| meta_key)
            .collect();

        let mut conn = self.connect().await?;
        Self::delete_meta_keys(&mut conn, &doomed).await
    }

    async fn clear(&self) -> Result<usize> {
        let mut conn = self.connect().await?;
        let meta_keys = Self::scan_keys(&mut conn, "urx:meta:*").await?;
        let deleted = Self::delete_meta_keys(&mut conn, &meta_keys).await?;

        // Payloads whose metadata key is already gone would otherwise be
        // orphaned forever: nothing else ever scans for them.
        let orphans = Self::scan_keys(&mut conn, "urx:cache:*").await?;
        if !orphans.is_empty() {
            let mut cmd = redis::cmd("DEL");
            for key in &orphans {
                cmd.arg(key);
            }
            cmd.query_async::<usize>(&mut conn)
                .await
                .context("Failed to delete orphaned entries from Redis")?;
        }

        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::types::CacheFilters;

    #[test]
    fn report_counts_validate_the_same_payload_as_cache_reads() {
        for json in [
            r#"{"urls":["a","b\"c"],"timestamp":"2020-01-01T00:00:00Z"}"#,
            r#"{"urls":["a"],"timestamp":"2020-01-01T00:00:00Z","baseline":true}"#,
            r#"{"urls":["a",1],"timestamp":"2020-01-01T00:00:00Z"}"#,
            r#"{"urls":["a"],"timestamp":"invalid"}"#,
            r#"{"urls":["a"],"timestamp":"2020-01-01T00:00:00Z","baseline":1}"#,
            r#"{"urls":["a"]}"#,
        ] {
            let expected =
                serde_json::from_str::<CacheEntry>(json).map_or(0, |entry| entry.urls.len());
            assert_eq!(count_payload_urls(json), expected, "{json}");
        }
    }

    #[tokio::test]
    async fn redis_stores_payload_and_metadata_in_one_command() -> Result<()> {
        use std::io::Write;
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("redis://{}", listener.local_addr()?);
        let cache = RedisCache {
            client: redis::Client::open(url.as_str())?,
            url,
        };
        let key = CacheKey::new("example.test", &[], &CacheFilters::default());
        let mut entry = CacheEntry::new(vec!["https://example.test/a".into()]);
        entry.baseline = true;

        let timeout = Duration::from_secs(5);
        let receive_command = async {
            let (stream, _) = listener.accept().await?;
            tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
                let mut stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(timeout))?;
                let mut parser = redis::Parser::new();
                loop {
                    let args: Vec<String> =
                        redis::from_redis_value(parser.parse_value(&mut stream)?)?;
                    stream.write_all(b"+OK\r\n")?;
                    // redis-rs sends CLIENT SETINFO while opening a connection.
                    if args.first().is_some_and(|command| command != "CLIENT") {
                        return Ok(args);
                    }
                }
            })
            .await?
        };
        let (stored, command) = tokio::time::timeout(timeout, async {
            tokio::join!(cache.set(&key, &entry), receive_command)
        })
        .await?;
        let command = command?;
        assert_eq!(command.len(), 5, "{command:?}");
        assert_eq!(command[0], "MSET");
        assert_eq!(command[1], cache.redis_key(&key));
        assert_eq!(command[3], cache.redis_meta_key(&key));
        let payload: CacheEntry = serde_json::from_str(&command[2])?;
        let metadata: serde_json::Value = serde_json::from_str(&command[4])?;
        assert_eq!(payload.urls, entry.urls);
        assert_eq!(metadata["baseline"], payload.baseline);
        assert_eq!(metadata["domain"], key.domain);
        stored?;
        Ok(())
    }

    async fn create_test_redis() -> Result<RedisCache> {
        // This test requires a Redis server running on localhost:6379
        // Skip if Redis is not available
        RedisCache::new("redis://127.0.0.1:6379").await
    }

    #[tokio::test]
    #[ignore] // Ignored by default since it requires Redis server
    async fn test_redis_cache_basic_operations() -> Result<()> {
        let cache = match create_test_redis().await {
            Ok(cache) => cache,
            Err(_) => {
                println!("Redis server not available, skipping test");
                return Ok(());
            }
        };

        let filters = CacheFilters {
            strict: true,
            ..Default::default()
        };

        let key = CacheKey::new("example.com", &["wayback".to_string()], &filters);
        let entry = CacheEntry::new(vec!["https://example.com/page1".to_string()]);

        // Clean up any existing data
        let _ = cache.delete(&key).await;

        assert!(cache.get(&key).await?.is_none());

        // Test set
        cache.set(&key, &entry).await?;

        assert!(cache.get(&key).await?.is_some());

        // Test get
        let retrieved = cache.get(&key).await?;
        assert!(retrieved.is_some());
        let retrieved_entry = retrieved.unwrap();
        assert_eq!(retrieved_entry.urls, vec!["https://example.com/page1"]);

        // Test delete
        cache.delete(&key).await?;
        assert!(cache.get(&key).await?.is_none());

        Ok(())
    }

    #[tokio::test]
    #[ignore] // Ignored by default since it requires Redis server
    async fn test_redis_cache_cleanup_expired() -> Result<()> {
        let cache = match create_test_redis().await {
            Ok(cache) => cache,
            Err(_) => {
                println!("Redis server not available, skipping test");
                return Ok(());
            }
        };

        let filters = CacheFilters {
            strict: true,
            ..Default::default()
        };

        let key = CacheKey::new("example.com", &["wayback".to_string()], &filters);

        // Create an old entry
        let mut old_entry = CacheEntry::new(vec!["https://example.com/old".to_string()]);
        old_entry.timestamp = Utc::now() - chrono::Duration::hours(2);

        cache.set(&key, &old_entry).await?;
        assert!(cache.get(&key).await?.is_some());

        // Clean up expired entries (1 hour TTL)
        cache.delete_expired(3600, false).await?;

        // Entry should be gone
        assert!(cache.get(&key).await?.is_none());

        Ok(())
    }
}
