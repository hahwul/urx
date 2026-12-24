use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use std::path::{Path, PathBuf};
use tokio::task;

use super::admin::{domain_matches, ttl_remaining_at, CacheAdmin, EntryMeta, Report, UrlCount};
use super::types::{CacheBackend, CacheEntry, CacheKey};

/// SQLite-based cache implementation
pub struct SqliteCache {
    db_path: PathBuf,
    open_flags: OpenFlags,
}

impl SqliteCache {
    /// Create a new SQLite cache
    pub async fn new<P: AsRef<Path>>(db_path: P) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();

        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .context("Failed to create cache directory")?;
        }

        let cache = Self {
            db_path,
            open_flags: OpenFlags::default(),
        };
        cache.initialize_db().await?;
        Ok(cache)
    }

    /// Inspect existing data without creating a database or migrating it.
    pub fn for_inspection(db_path: PathBuf) -> Self {
        Self {
            db_path,
            open_flags: OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        }
    }

    /// Initialize the database schema
    async fn initialize_db(&self) -> Result<()> {
        self.with_connection(|conn| {
            // Hold the write lock across the schema check and migration so
            // two processes cannot both decide to add the same column.
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            tx.execute(
                r#"
                CREATE TABLE IF NOT EXISTS url_cache (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    cache_key TEXT UNIQUE NOT NULL,
                    domain TEXT NOT NULL,
                    providers TEXT NOT NULL,
                    filters_hash TEXT NOT NULL,
                    urls TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    baseline INTEGER NOT NULL DEFAULT 0
                )
                "#,
                [],
            )
            .context("Failed to create cache table")?;

            tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_cache_key ON url_cache(cache_key)",
                [],
            )
            .context("Failed to create cache key index")?;

            tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_domain ON url_cache(domain)",
                [],
            )
            .context("Failed to create domain index")?;

            tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_timestamp ON url_cache(timestamp)",
                [],
            )
            .context("Failed to create timestamp index")?;

            // Added after the table shipped, so older databases gain it here.
            let has_baseline: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('url_cache') WHERE name = 'baseline'",
                [],
                |row| row.get(0),
            )?;
            if !has_baseline {
                tx.execute(
                    "ALTER TABLE url_cache ADD COLUMN baseline INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .context("Failed to add baseline column")?;
            }

            tx.commit().context("Failed to commit the cache schema")
        })
        .await
    }

    /// Execute a database operation in a blocking task
    async fn with_connection<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let db_path = self.db_path.clone();
        let flags = self.open_flags;
        task::spawn_blocking(move || {
            let conn = Connection::open_with_flags(&db_path, flags)
                .context("Failed to open SQLite database")?;
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            f(&conn)
        })
        .await?
    }

    /// Delete rows by primary key inside one transaction, reclaiming space when
    /// the delete was large enough to be worth a `VACUUM`.
    async fn delete_ids(&self, ids: Vec<i64>) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        self.with_connection(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut deleted = 0usize;
            {
                let mut stmt = tx.prepare("DELETE FROM url_cache WHERE id = ?1")?;
                for id in &ids {
                    deleted += stmt.execute(params![id])?;
                }
            }
            tx.commit()?;

            // Reclaiming pages costs a full rewrite, so it is only worth it
            // once a meaningful number of rows went.
            if deleted > 10 {
                conn.execute("VACUUM", [])?;
            }
            Ok(deleted)
        })
        .await
    }
}

#[async_trait]
impl CacheBackend for SqliteCache {
    async fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>> {
        let cache_key = format!("{}", key);

        self.with_connection(move |conn| {
            let mut stmt = conn
                .prepare("SELECT urls, timestamp, baseline FROM url_cache WHERE cache_key = ?1")?;

            let result = stmt
                .query_row(params![cache_key], |row| {
                    let urls_json: String = row.get(0)?;
                    let timestamp_str: String = row.get(1)?;

                    let urls: Vec<String> = serde_json::from_str(&urls_json).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;

                    let timestamp: DateTime<Utc> = timestamp_str.parse().map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;

                    Ok(CacheEntry {
                        urls,
                        timestamp,
                        baseline: row.get(2)?,
                    })
                })
                .optional()?;

            Ok(result)
        })
        .await
    }

    async fn set(&self, key: &CacheKey, entry: &CacheEntry) -> Result<()> {
        let cache_key = format!("{}", key);
        let domain = key.domain.clone();
        let providers = serde_json::to_string(&key.providers)?;
        let filters_hash = key.filters_hash.clone();
        let urls = serde_json::to_string(&entry.urls)?;
        let timestamp = entry.timestamp.to_rfc3339();
        let baseline = entry.baseline;

        self.with_connection(move |conn| {
            conn.execute(
                r#"
                INSERT OR REPLACE INTO url_cache
                (cache_key, domain, providers, filters_hash, urls, timestamp, baseline)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                "#,
                params![
                    cache_key,
                    domain,
                    providers,
                    filters_hash,
                    urls,
                    timestamp,
                    baseline
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn delete(&self, key: &CacheKey) -> Result<()> {
        let cache_key = format!("{}", key);

        self.with_connection(move |conn| {
            conn.execute(
                "DELETE FROM url_cache WHERE cache_key = ?1",
                params![cache_key],
            )?;
            Ok(())
        })
        .await
    }

    fn admin(&self) -> Option<&dyn CacheAdmin> {
        Some(self)
    }
}

/// Reuse the same wildcard, Unicode and host/path rules as cache drop.
/// The filter is private to this inspection connection.
fn register_domain_filter(conn: &Connection, pattern: String) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags as Flags;

    conn.create_scalar_function(
        "urx_matches_domain",
        1,
        Flags::SQLITE_UTF8 | Flags::SQLITE_DETERMINISTIC | Flags::SQLITE_DIRECTONLY,
        move |ctx| Ok(domain_matches(&pattern, ctx.get_raw(0).as_str()?)),
    )
}

const CHUNK_BYTES: usize = 256 * 1024;

/// SQLite incremental reads expose the raw bytes of a stored column.
/// Keep the ordinary SELECT for other encodings and nonstandard schemas.
fn can_read_incrementally(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT (SELECT encoding FROM pragma_encoding) = 'UTF-8'
            AND EXISTS (SELECT 1 FROM pragma_table_list('url_cache')
                        WHERE schema = 'main' AND type = 'table' AND wr = 0)
            AND EXISTS (SELECT 1 FROM pragma_table_xinfo('url_cache')
                        WHERE name = 'urls' AND type = 'TEXT' COLLATE NOCASE AND hidden = 0)
            AND NOT EXISTS (SELECT 1 FROM pragma_table_xinfo('url_cache')
                            WHERE name = '_rowid_' COLLATE NOCASE)",
        [],
        |row| row.get(0),
    )
}

/// Read large arrays in batches so SQLite never has to materialize the
/// whole value. The SELECT cursor holds the same snapshot as this handle.
fn count_large_row(conn: &Connection, rowid: i64, buf: &mut [u8]) -> Result<usize> {
    let blob = conn.blob_open(rusqlite::MAIN_DB, "url_cache", "urls", rowid, true)?;
    let mut offset = 0;
    let mut total = 0;
    let mut prefix: &[u8] = b"";
    loop {
        // Leave room for a closing quote and array bracket. Reconstruct
        // the opening delimiter in memory only, never in the database.
        buf[..prefix.len()].copy_from_slice(prefix);
        let end = buf.len() - 2;
        let n = blob.read_at(&mut buf[prefix.len()..end], offset)?;
        let len = prefix.len() + n;
        if offset + n == blob.len() {
            // An empty suffix after a comma is a trailing comma.
            let count = count_urls(std::str::from_utf8(&buf[..len])?);
            return Ok(if count == 0 { 0 } else { total + count });
        }

        // Try ending the batch between two strings. A comma inside a
        // string can look like a separator, so validate before advancing.
        let comma = (0..len)
            .rev()
            .find(|&i| buf[i] == b',' && buf[..i].trim_ascii_end().ends_with(b"\""));
        if let Some(i) = comma {
            buf[i] = b']';
            let count = count_urls(std::str::from_utf8(&buf[..=i])?);
            if count != 0 {
                total += count;
                offset += i + 1 - prefix.len();
                prefix = b"[";
                continue;
            }
            buf[i] = b',';
        }

        // A single string can span many batches. Only count it in the
        // batch containing its real closing quote. Serde rejects a cut
        // inside an escape or surrogate pair.
        let cut = match std::str::from_utf8(&buf[..len]) {
            Ok(_) => len,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(e) => return Err(e.into()),
        };
        buf[cut..cut + 2].copy_from_slice(b"\"]");
        let Ok(UrlCount(count)) = serde_json::from_slice(&buf[..cut + 2]) else {
            break;
        };
        total += count - 1;
        offset += cut - prefix.len();
        prefix = b"[\"";
    }

    // If neither boundary is usable, run the standard streaming decoder
    // from the beginning. Positional reads leave the cursor at zero.
    count_reader(std::io::BufReader::with_capacity(CHUNK_BYTES, blob))
}

fn count_reader(reader: impl std::io::Read) -> Result<usize> {
    match serde_json::from_reader::<_, UrlCount>(reader) {
        Ok(count) => Ok(count.0),
        Err(e) if e.is_io() => Err(e.into()),
        Err(_) => Ok(0),
    }
}

/// A corrupt payload still counts as an entry with zero URLs.
fn count_urls(json: &str) -> usize {
    serde_json::from_str::<UrlCount>(json).map_or(0, |count| count.0)
}

#[async_trait]
impl CacheAdmin for SqliteCache {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    fn location(&self) -> String {
        self.db_path.display().to_string()
    }

    async fn inspect<R: Report>(&self, mut report: R) -> Result<R> {
        self.with_connection(move |conn| {
            // An empty SQLite file has no cache table until the first write.
            if !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'url_cache')",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                return Ok(report);
            }
            let incremental = R::COUNT_URLS && can_read_incrementally(conn)?;
            let mut sql = if !R::COUNT_URLS {
                String::from("SELECT domain, timestamp FROM url_cache")
            } else if incremental {
                // octet_length reads the record header without fetching the text.
                format!("SELECT domain, timestamp, CASE
                            WHEN octet_length(urls) > {CHUNK_BYTES} AND typeof(urls) = 'text'
                            THEN _rowid_
                            ELSE urls END FROM url_cache")
            } else {
                String::from("SELECT domain, timestamp, urls FROM url_cache")
            };
            // By rows.next(), SQLite has already materialized the payload.
            // Filter on the domain before projecting the other columns.
            if let Some(pattern) = report.domain_pattern() {
                register_domain_filter(conn, pattern.to_owned())?;
                sql.push_str(" WHERE urx_matches_domain(domain)");
            }
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            let mut buffer = Vec::new();
            while let Some(row) = rows.next()? {
                let domain = row.get_ref(0)?.as_str()?;
                // The cache writer emits RFC 3339. Keep the more permissive
                // parser for legacy entries with e.g. an unpadded month.
                let raw = row.get_ref(1)?.as_str()?;
                let Ok(timestamp) = DateTime::parse_from_rfc3339(raw)
                    .map(|time| time.to_utc())
                    .or_else(|_| raw.parse::<DateTime<Utc>>()) else {
                    report.record_undated(domain.to_owned());
                    continue;
                };
                let url_count = if R::COUNT_URLS {
                    match row.get_ref(2)? {
                        rusqlite::types::ValueRef::Integer(id) if incremental => {
                            buffer.resize(CHUNK_BYTES + 2, 0);
                            count_large_row(conn, id, &mut buffer)?
                        }
                        value => count_urls(value.as_str()?),
                    }
                } else {
                    0
                };
                report.record(EntryMeta {
                    domain: domain.to_owned(),
                    url_count,
                    timestamp,
                });
            }
            Ok(report)
        })
        .await
    }

    async fn size_bytes(&self) -> Result<Option<u64>> {
        let db_path = self.db_path.clone();
        // The write-ahead log and shared-memory files are part of what the
        // cache costs on disk, so a size that ignored them would read low right
        // after a big scan.
        Ok(task::spawn_blocking(move || {
            let mut total = 0u64;
            let mut found = false;
            for suffix in ["", "-wal", "-shm"] {
                let mut path = db_path.clone().into_os_string();
                path.push(suffix);
                if let Ok(meta) = std::fs::metadata(std::path::PathBuf::from(path)) {
                    total += meta.len();
                    found = true;
                }
            }
            found.then_some(total)
        })
        .await?)
    }

    async fn delete_expired_at(
        &self,
        ttl_seconds: u64,
        keep_baselines: bool,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        // Selected and tested in Rust rather than compared as SQL strings, so
        // the sweep uses exactly the expiry rule `CacheEntry::is_expired` uses
        // — including its clock-skew guard — and a row stored in some other
        // timestamp format can't be deleted by a lexicographic accident.
        let doomed: Vec<i64> = self
            .with_connection(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT id, timestamp FROM url_cache WHERE ?1 = 0 OR baseline = 0")?;
                let rows = stmt
                    .query_map(params![keep_baselines], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows
                    .into_iter()
                    .filter_map(|(id, ts)| {
                        let ts = ts.parse::<DateTime<Utc>>().ok()?;
                        ttl_remaining_at(ts, ttl_seconds, now)
                            .is_none()
                            .then_some(id)
                    })
                    .collect())
            })
            .await?;

        self.delete_ids(doomed).await
    }

    async fn delete_domains(&self, patterns: &[String]) -> Result<usize> {
        let patterns = patterns.to_vec();
        let doomed: Vec<i64> = self
            .with_connection(move |conn| {
                let mut stmt = conn.prepare("SELECT id, domain FROM url_cache")?;
                let mut rows = stmt.query([])?;
                let mut ids = Vec::new();
                while let Some(row) = rows.next()? {
                    let domain = row.get_ref(1)?.as_str()?;
                    if patterns.iter().any(|p| domain_matches(p, domain)) {
                        ids.push(row.get(0)?);
                    }
                }
                Ok(ids)
            })
            .await?;

        self.delete_ids(doomed).await
    }

    async fn clear(&self) -> Result<usize> {
        self.with_connection(move |conn| {
            let deleted = conn.execute("DELETE FROM url_cache", [])?;
            // Always, unlike the incremental deletes: an emptied table should
            // hand the disk space back rather than leave a multi-megabyte file
            // that makes `urx cache stats` look like the clear did nothing.
            conn.execute("VACUUM", [])?;
            Ok(deleted)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::types::CacheFilters;
    use tempfile::tempdir;

    #[test]
    fn counting_matches_string_array_deserialization() {
        for json in [
            "[]",
            r#" ["", "x", "x", "🦀", "\uD83E\uDD80", "\\", "\""] "#,
            r#"["a", 3]"#,
            r#"["a", []]"#,
            r#"["a", {}]"#,
            r#"["a", "\uD800"]"#,
            r#"["a",]"#,
            r#"["a"] []"#,
            r#"{"urls":["a"]}"#,
            r#"["a""#,
        ] {
            let expected = serde_json::from_str::<Vec<String>>(json).map_or(0, |v| v.len());
            assert_eq!(count_urls(json), expected, "{json}");
        }
    }

    #[test]
    fn incremental_counts_match_serde_across_boundaries() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("CREATE TABLE url_cache (urls TEXT)")?;
        let cases = [
            r#"["alpha","bravo","charlie","delta","echo","foxtrot",""]"#,
            r#"["",",","\",","\\", "a,b" , "z", "a\nb", "one"]"#,
            r#"["first","🦀한글🦀🦀🦀🦀🦀","\uD83E\uDD80","last"]"#,
            r#"["first","a string with no delimiters for several chunks","last"]"#,
            r#"["first","second","third","fourth",]"#,
            r#"["first","second","third",42]"#,
            r#"["first","second","third","\uD800"]"#,
            r#"["first","second","third"] trailing data"#,
            r#"["first","second","third","missing end"#,
            r#"["first","second","third"]"#,
        ];

        for json in cases {
            conn.execute("INSERT INTO url_cache VALUES (?1)", [json])?;
            let expected = serde_json::from_str::<Vec<String>>(json).map_or(0, |v| v.len());
            for size in 8..=json.len() {
                let mut buf = vec![0; size + 2];
                let count = count_large_row(&conn, conn.last_insert_rowid(), &mut buf)?;
                assert_eq!(count, expected, "{json} with {size} byte chunks");
            }
        }
        Ok(())
    }

    #[test]
    fn read_failures_are_not_reported_as_zero_urls() -> Result<()> {
        struct FailedRead;
        impl std::io::Read for FailedRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("unreadable cache"))
            }
        }
        assert!(count_reader(FailedRead)
            .unwrap_err()
            .to_string()
            .contains("unreadable cache"));

        let conn = Connection::open_in_memory()?;
        conn.execute_batch("CREATE TABLE url_cache(urls TEXT);
                            INSERT INTO url_cache VALUES (CAST(x'5B22FF30303030303030225D' AS TEXT))")?;
        assert!(count_large_row(&conn, 1, &mut [0; 10]).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn reports_read_large_and_small_rows_without_rewriting_them() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("mixed.db");
        let urls = format!("[{}\"last\"]", "\"a\",".repeat(CHUNK_BYTES));
        {
            let conn = Connection::open(&path)?;
            conn.execute_batch("CREATE TABLE url_cache (domain TEXT, timestamp TEXT, urls TEXT)")?;
            assert!(can_read_incrementally(&conn)?);
            for (timestamp, payload) in [
                ("2020-01-01T00:00:00Z", urls.as_str()),
                ("2020-1-2 3:4:5 UTC", r#"["x"]"#),
                ("2020-01-02T18:30:00.003+09:00", &format!("{urls} trailing")),
            ] {
                conn.execute(
                    "INSERT INTO url_cache VALUES ('mixed.test', ?1, ?2)",
                    [timestamp, payload],
                )?;
            }
        }
        let before = std::fs::read(&path)?;
        let cache = SqliteCache::for_inspection(path.clone());
        let mut counts: Vec<_> = cache
            .entries()
            .await?
            .into_iter()
            .map(|e| e.url_count)
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, [0, 1, CHUNK_BYTES + 1]);
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    }

    #[tokio::test]
    async fn reports_keep_sqlite_decoding_for_nonstandard_tables() -> Result<()> {
        let dir = tempdir()?;
        for (i, schema) in [
            "PRAGMA encoding = 'UTF-16'; CREATE TABLE url_cache (domain TEXT, timestamp TEXT, urls TEXT)",
            "CREATE TABLE url_cache (domain TEXT PRIMARY KEY, timestamp TEXT, urls TEXT) WITHOUT ROWID",
            "CREATE TABLE url_cache (_rowid_ INTEGER, domain TEXT, timestamp TEXT, urls TEXT)",
        ].iter().enumerate() {
            let path = dir.path().join(format!("{i}.db"));
            {
                let conn = Connection::open(&path)?;
                conn.execute_batch(schema)?;
                assert!(!can_read_incrementally(&conn)?);
                let urls = format!(r#"["{}","한글"]"#, "x".repeat(CHUNK_BYTES));
                conn.execute("INSERT INTO url_cache (domain, timestamp, urls) VALUES ('a.test','2020-01-01T00:00:00Z',?1)", [urls])?;
            }
            let entries = SqliteCache::for_inspection(path).entries().await?;
            assert_eq!(entries[0].url_count, 2);
        }
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_openers_can_read_a_migrated_legacy_cache() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("legacy.db");
        let key = CacheKey::new("legacy.test", &[], &CacheFilters::default());
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE url_cache (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    cache_key TEXT UNIQUE NOT NULL,
                    domain TEXT NOT NULL,
                    providers TEXT NOT NULL,
                    filters_hash TEXT NOT NULL,
                    urls TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
                );",
            )?;
            conn.execute(
                "INSERT INTO url_cache (cache_key, domain, providers, filters_hash, urls, timestamp)
                 VALUES (?1, ?2, '[]', ?3, ?4, ?5)",
                params![
                    key.to_string(),
                    key.domain,
                    key.filters_hash,
                    r#"["https://legacy.test/a"]"#,
                    Utc::now().to_rfc3339()
                ],
            )?;
        }

        let (first, second) = tokio::join!(SqliteCache::new(&db_path), SqliteCache::new(&db_path));
        for cache in [first?, second?] {
            let entry = cache.get(&key).await?.expect("legacy entry should survive");
            assert_eq!(entry.urls, ["https://legacy.test/a"]);
            assert!(!entry.baseline);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_cache_basic_operations() -> Result<()> {
        let temp_dir = tempdir()?;
        let db_path = temp_dir.path().join("test.db");

        let cache = SqliteCache::new(&db_path).await?;

        let filters = CacheFilters {
            strict: true,
            ..Default::default()
        };

        let key = CacheKey::new("example.com", &["wayback".to_string()], &filters);
        let entry = CacheEntry::new(vec!["https://example.com/page1".to_string()]);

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

    /// Store one entry under a distinct key, dated `age_secs` in the past.
    async fn seed(
        cache: &SqliteCache,
        domain: &str,
        tag: &str,
        urls: usize,
        age_secs: i64,
    ) -> Result<()> {
        let filters = CacheFilters {
            presets: vec![tag.to_string()],
            ..Default::default()
        };
        let key = CacheKey::new(domain, &["wayback".to_string()], &filters);
        let mut entry = CacheEntry::new(
            (0..urls)
                .map(|i| format!("https://{domain}/{tag}/{i}"))
                .collect(),
        );
        entry.timestamp = Utc::now() - chrono::Duration::seconds(age_secs);
        cache.set(&key, &entry).await
    }

    async fn admin_cache(dir: &tempfile::TempDir) -> Result<SqliteCache> {
        SqliteCache::new(dir.path().join("admin.db")).await
    }

    #[tokio::test]
    async fn admin_entries_report_domain_url_count_and_age() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;

        seed(&cache, "example.com", "a", 3, 60).await?;
        seed(&cache, "example.com", "b", 2, 7200).await?;
        seed(&cache, "other.test", "a", 1, 10).await?;

        let mut entries = cache.entries().await?;
        entries.sort_by_key(|e| e.timestamp);

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].domain, "example.com");
        assert_eq!(entries[0].url_count, 2);
        assert_eq!(
            entries.iter().map(|e| e.url_count).sum::<usize>(),
            6,
            "{entries:?}"
        );

        // The database file exists and is measured, WAL sidecars included.
        assert!(cache.size_bytes().await?.unwrap() > 0);
        Ok(())
    }

    #[tokio::test]
    async fn admin_reports_an_empty_cache_rather_than_failing() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;

        assert!(cache.entries().await?.is_empty());
        assert_eq!(cache.delete_expired(3600, false).await?, 0);
        assert_eq!(cache.delete_domains(&["example.com".to_string()]).await?, 0);
        assert_eq!(cache.clear().await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn prune_uses_the_inspection_time_even_if_deletion_runs_later() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;
        seed(&cache, "boundary.test", "a", 1, 7200).await?;
        let timestamp = cache.entries().await?[0].timestamp;
        let expiry = timestamp + chrono::Duration::seconds(3600);
        let before = expiry - chrono::Duration::milliseconds(1);
        assert_eq!(cache.delete_expired_at(3600, false, before).await?, 0);
        assert_eq!(cache.delete_expired_at(3600, false, expiry).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn prune_removes_only_what_the_ttl_actually_covers() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;

        seed(&cache, "fresh.test", "a", 1, 60).await?;
        seed(&cache, "stale.test", "a", 1, 7200).await?;
        seed(&cache, "stale.test", "b", 1, 90_000).await?;

        assert_eq!(cache.delete_expired(3600, false).await?, 2);
        let left = cache.entries().await?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].domain, "fresh.test");

        // Idempotent: a second sweep has nothing left to take.
        assert_eq!(cache.delete_expired(3600, false).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn prune_with_a_huge_ttl_deletes_nothing() -> Result<()> {
        // The `--cache-ttl` overflow that would otherwise put the cutoff in the
        // future and wipe the cache — the same hazard `ttl_remaining` guards.
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;
        seed(&cache, "example.com", "a", 1, 90_000).await?;

        assert_eq!(cache.delete_expired(u64::MAX, false).await?, 0);
        assert_eq!(cache.entries().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn drop_matches_domains_exactly_unless_a_wildcard_says_otherwise() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;

        seed(&cache, "example.com", "a", 1, 10).await?;
        seed(&cache, "example.com", "b", 1, 20).await?;
        seed(&cache, "api.example.com", "a", 1, 30).await?;
        seed(&cache, "notexample.com", "a", 1, 40).await?;

        // Exact: both entries for the domain go, and nothing that merely
        // contains the name does.
        assert_eq!(cache.delete_domains(&["example.com".to_string()]).await?, 2);
        let left: Vec<String> = cache
            .entries()
            .await?
            .into_iter()
            .map(|e| e.domain)
            .collect();
        assert!(left.contains(&"api.example.com".to_string()), "{left:?}");
        assert!(left.contains(&"notexample.com".to_string()), "{left:?}");

        // Wildcards reach subdomains when asked to.
        assert_eq!(
            cache.delete_domains(&["*.example.com".to_string()]).await?,
            1
        );
        assert_eq!(cache.entries().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn clear_empties_the_table_and_reclaims_the_file() -> Result<()> {
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;

        for i in 0..15 {
            seed(&cache, &format!("d{i}.test"), "a", 40, 10).await?;
        }
        let before = cache.size_bytes().await?.unwrap();

        assert_eq!(cache.clear().await?, 15);
        assert!(cache.entries().await?.is_empty());
        // VACUUM runs unconditionally on clear, so the file must not stay at
        // its full size and make `cache stats` look like nothing happened.
        assert!(
            cache.size_bytes().await?.unwrap() < before,
            "file did not shrink after clear"
        );

        // The cache is still usable afterwards.
        seed(&cache, "again.test", "a", 1, 0).await?;
        assert_eq!(cache.entries().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_corrupt_row_is_reported_not_fatal() -> Result<()> {
        // `urx cache` is the tool you reach for *because* the cache looks
        // wrong, so a row whose payload no longer parses must not abort the
        // report. It still counts as an entry, with zero URLs.
        let dir = tempdir()?;
        let cache = admin_cache(&dir).await?;
        seed(&cache, "good.test", "a", 2, 10).await?;

        let db_path = dir.path().join("admin.db");
        tokio::task::spawn_blocking(move || -> Result<()> {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO url_cache (cache_key, domain, providers, filters_hash, urls, timestamp)
                 VALUES ('broken', 'bad.test', '[]', 'h', 'not json', ?1)",
                params![Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await??;

        let entries = cache.entries().await?;
        assert_eq!(entries.len(), 2, "{entries:?}");
        let bad = entries.iter().find(|e| e.domain == "bad.test").unwrap();
        assert_eq!(bad.url_count, 0);

        // ...and it can still be dropped.
        assert_eq!(cache.delete_domains(&["bad.test".to_string()]).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_cache_multiple_entries() -> Result<()> {
        let temp_dir = tempdir()?;
        let db_path = temp_dir.path().join("test.db");

        let cache = SqliteCache::new(&db_path).await?;

        let filters = CacheFilters {
            strict: true,
            ..Default::default()
        };

        let key1 = CacheKey::new("example.com", &["wayback".to_string()], &filters);
        let key2 = CacheKey::new("test.com", &["wayback".to_string()], &filters);

        let entry1 = CacheEntry::new(vec!["https://example.com/page1".to_string()]);
        let entry2 = CacheEntry::new(vec!["https://test.com/page1".to_string()]);

        cache.set(&key1, &entry1).await?;
        cache.set(&key2, &entry2).await?;

        // Retrieve and verify
        let retrieved1 = cache.get(&key1).await?.unwrap();
        let retrieved2 = cache.get(&key2).await?.unwrap();

        assert_eq!(retrieved1.urls, vec!["https://example.com/page1"]);
        assert_eq!(retrieved2.urls, vec!["https://test.com/page1"]);

        Ok(())
    }
}
