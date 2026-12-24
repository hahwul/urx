use rusqlite::Connection;
use std::path::Path;
use std::process::Command;

fn cache_command(home: &Path, cache_path: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_urx"));
    cmd.arg("--config")
        .arg(home.join("config.toml"))
        .arg("--cache-path")
        .arg(cache_path)
        .arg("cache")
        .env("HOME", home)
        .env("APPDATA", home);
    cmd
}

fn run(home: &Path, cache_path: &Path, action: &[&str]) -> anyhow::Result<serde_json::Value> {
    let output = cache_command(home, cache_path)
        .args(["-f", "json"])
        .args(action)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn reports_can_read_a_legacy_cache_without_migrating_it() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("cache.db");
    {
        let conn = Connection::open(&path)?;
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
            );
            INSERT INTO url_cache (cache_key, domain, providers, filters_hash, urls, timestamp)
            VALUES ('key', 'example.test', '[]', 'hash', '[]', '2024-01-02T03:04:05Z');",
        )?;
    }
    let original = std::fs::read(&path)?;

    assert_eq!(run(home, &path, &["stats"])?["entries"], 1);
    assert_eq!(run(home, &path, &["list"])?[0]["domain"], "example.test");
    assert_eq!(
        run(home, &path, &["prune", "--dry-run"])?["would_delete"],
        1
    );
    assert_eq!(
        run(home, &path, &["drop", "example.test", "--dry-run"])?["would_delete"],
        1
    );
    assert_eq!(std::fs::read(&path)?, original);

    assert_eq!(run(home, &path, &["drop", "example.test"])?["dropped"], 1);
    assert_eq!(run(home, &path, &["stats"])?["entries"], 0);
    Ok(())
}

#[test]
fn reports_leave_an_empty_or_missing_cache_alone() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let missing = home.join("missing.db");
    let empty = home.join("empty.db");
    std::fs::write(&empty, "")?;

    assert_eq!(run(home, &missing, &["stats"])?["entries"], 0);
    for path in [&missing, &empty] {
        for action in [&["prune", "--dry-run"][..], &["drop", "--dry-run", "*"]] {
            assert_eq!(run(home, path, action)?["would_delete"], 0);
        }
    }
    assert!(!missing.exists());
    assert_eq!(run(home, &empty, &["list"])?, serde_json::json!([]));
    assert_eq!(std::fs::metadata(&empty)?.len(), 0);
    let error = run(home, home, &["stats"]).unwrap_err();
    assert!(error.to_string().contains("Failed to open SQLite database"));
    Ok(())
}

#[test]
fn reports_group_valid_rows_and_preserve_corrupt_payload_counts() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("cache.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            r#"CREATE TABLE url_cache (domain TEXT, urls TEXT, timestamp TEXT);
            INSERT INTO url_cache VALUES
                ('b.test', '["one","two"]', '2020-01-02T00:00:00Z'),
                ('a.test', '["quote\"","\u2603",""]', '2020-01-01T00:00:00Z'),
                ('a.test', '["invalid",null]', '2020-01-02T00:00:00Z'),
                ('a.test', '["extra"] trailing', '2020-01-01T00:00:00Z'),
                ('skipped.test', '["one"]', 'invalid');"#,
        )?;
    }
    let stats = run(home, &path, &["stats"])?;
    assert_eq!(stats["entries"], 4);
    assert_eq!(stats["expired_entries"], 4);
    assert_eq!(stats["domains"], 2);
    assert_eq!(stats["urls"], 5);
    assert_eq!(stats["oldest"], "2020-01-01T00:00:00Z");
    assert_eq!(stats["newest"], "2020-01-02T00:00:00Z");

    let rows = run(home, &path, &["list"])?;
    assert_eq!(rows[0]["domain"], "a.test");
    assert_eq!(rows[0]["urls"], 3);
    assert_eq!(rows[0]["entries"], 3);
    assert_eq!(rows[1]["domain"], "b.test");
    assert_eq!(
        run(home, &path, &["list", "--domain", "A.*"])?,
        serde_json::json!([rows[0]])
    );
    Ok(())
}

#[test]
fn sqlite_filters_before_evaluating_the_payload_column() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("cache.db");
    {
        // Reading the excluded payload raises an SQLite error. Checking
        // the result alone would miss a filter applied after rows.next().
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            r#"CREATE TABLE url_cache (domain TEXT, timestamp TEXT);
            INSERT INTO url_cache VALUES
                ('Ä.test/shop', '2020-01-01T00:00:00Z'),
                ('excluded.test', '2020-01-02T00:00:00Z');
            ALTER TABLE url_cache ADD COLUMN urls TEXT AS (
                CASE WHEN domain='excluded.test' THEN abs(-9223372036854775808)
                ELSE '["a","b"]' END
            ) VIRTUAL;"#,
        )?;
    }

    for pattern in ["ä.TEST", "Ä*.test", "ä.TEST/SHOP"] {
        let rows = run(home, &path, &["list", "--domain", pattern])?;
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["domain"], "Ä.test/shop");
        assert_eq!(rows[0]["urls"], 2);
    }
    assert!(run(home, &path, &["list", "--domain", "*"])
        .unwrap_err()
        .to_string()
        .contains("integer overflow"));
    Ok(())
}

#[test]
fn maintenance_uses_metadata_and_counts_overlapping_matches_once() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("cache.db");
    {
        let conn = Connection::open(&path)?;
        // A BLOB would fail a TEXT read. Maintenance never needs the payload.
        conn.execute_batch(
            "CREATE TABLE url_cache (id INTEGER PRIMARY KEY, cache_key TEXT, domain TEXT,
                urls TEXT, timestamp TEXT, baseline INTEGER DEFAULT 0);
            INSERT INTO url_cache (domain, urls, timestamp) VALUES
                ('a.test', x'FF', '2020-01-01T00:00:00Z'),
                ('a.test', x'FF', '2020-01-02T00:00:00Z'),
                ('b.test', x'FF', '2020-01-01T00:00:00Z'),
                ('c.test', x'FF', '2999-01-01T00:00:00Z');",
        )?;
    }
    let drop = run(home, &path, &["drop", "a.*", "A.test", "absent", "absent"])?;
    assert_eq!(drop["dropped"], 2);
    assert_eq!(
        drop["domains"],
        serde_json::json!([{"domain": "a.test", "entries": 2}])
    );
    assert_eq!(drop["unmatched"], serde_json::json!(["absent", "absent"]));
    let prune = run(home, &path, &["prune"])?;
    assert_eq!(prune["pruned"], 1);
    assert_eq!(prune["remaining"], 1);
    assert!(run(home, &path, &["clear"])
        .unwrap_err()
        .to_string()
        .contains("--yes"));
    assert_eq!(run(home, &path, &["clear", "--yes"])?["cleared"], 1);
    Ok(())
}

#[test]
fn dry_runs_match_deletions_without_writing_the_database() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("cache.db");
    // Expired baselines are pruned. A malformed timestamp prevents expiry,
    // but does not protect a matching domain from an explicit drop.
    Connection::open(&path)?.execute_batch(
        "CREATE TABLE url_cache (id INTEGER PRIMARY KEY, cache_key TEXT, domain TEXT,
            urls TEXT, timestamp TEXT, baseline INTEGER DEFAULT 0);
         INSERT INTO url_cache (domain, urls, timestamp, baseline) VALUES
            ('old.test', x'FF', '2020-01-01T00:00:00Z', 1),
            ('a.test', x'FF', '2999-01-01T00:00:00Z', 0),
            ('a.test', x'FF', 'invalid', 0),
            ('b.test', x'FF', '2999-01-01T00:00:00Z', 0);",
    )?;
    let original = std::fs::read(&path)?;
    let prune = run(home, &path, &["prune", "--dry-run", "--cache-ttl", "60"])?;
    assert_eq!(
        prune,
        serde_json::json!({
            "would_delete": 1, "would_retain": 3, "ttl_seconds": 60, "include_baselines": true
        })
    );
    let output = cache_command(home, &path)
        .args([
            "drop",
            "a.*",
            "A.test",
            "absent",
            "--dry-run",
            "-f",
            "jsonl",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::str::from_utf8(&output.stdout)?.lines().count(), 1);
    let drop: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        drop,
        serde_json::json!({
            "would_delete": 2, "domains": [{"domain": "a.test", "entries": 2}],
            "unmatched": ["absent"]
        })
    );
    assert_eq!(std::fs::read(&path)?, original);

    let pruned = run(home, &path, &["prune", "--cache-ttl", "60"])?;
    assert_eq!(pruned["pruned"], prune["would_delete"]);
    assert_eq!(pruned["remaining"], prune["would_retain"]);
    let dropped = run(home, &path, &["drop", "a.*", "A.test", "absent"])?;
    assert_eq!(dropped["dropped"], drop["would_delete"]);
    assert_eq!(dropped["domains"], drop["domains"]);
    assert_eq!(dropped["unmatched"], drop["unmatched"]);
    Ok(())
}

#[test]
fn plain_reports_flush_complete_lines_for_every_action() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("missing.db");
    for (args, expected) in [
        (&["stats"][..], "The cache is empty."),
        (&["list"], "The cache is empty."),
        (
            &["drop", "missing.test"],
            "No cached entry matched: missing.test",
        ),
        (&["prune"], "Nothing to prune:"),
        (&["prune", "--dry-run"], "expired --incremental baselines"),
        (
            &["drop", "missing.test", "--dry-run"],
            "Would delete 0 entries",
        ),
        (&["clear", "--yes"], "The cache was already empty."),
    ] {
        let output = cache_command(home, &path).args(args).output()?;
        let text = std::str::from_utf8(&output.stdout)?;
        assert!(output.status.success(), "{output:?}");
        assert!(text.contains(expected) && text.ends_with('\n'), "{text:?}");
    }
    assert!(!path.exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn report_flush_ignores_only_a_closed_reader() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let path = home.join("missing.db");
    let mut cmd = cache_command(home, &path);
    cmd.args(["-f", "json", "stats"]);
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    assert!(cmd.stdout(writer).output()?.status.success());
    let full = std::fs::OpenOptions::new().write(true).open("/dev/full")?;
    assert!(!cmd.stdout(full).output()?.status.success());
    Ok(())
}

#[cfg(feature = "redis-cache")]
async fn redis_report(
    action: &[&str],
    replies: Vec<Vec<(&'static str, &'static str)>>,
) -> anyhow::Result<serde_json::Value> {
    use std::io::Write;
    use std::time::Duration;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("redis://{}", listener.local_addr()?);
    let mut cmd = tokio::process::Command::from(cache_command(home, &home.join("missing.db")));
    cmd.kill_on_drop(true)
        .args(["--cache-type", "redis", "--redis-url", &url, "-f", "json"])
        .args(action);

    let timeout = Duration::from_secs(10);
    let serve = async {
        for commands in replies {
            let (stream, _) = listener.accept().await?;
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let mut stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(timeout))?;
                let mut parser = redis::Parser::new();
                for (expected, reply) in commands {
                    loop {
                        let args: Vec<String> =
                            redis::from_redis_value(parser.parse_value(&mut stream)?)?;
                        if args[0] == "CLIENT" {
                            stream.write_all(b"+OK\r\n")?;
                            continue;
                        }
                        anyhow::ensure!(
                            args.join(" ") == expected,
                            "expected {expected}, got {args:?}"
                        );
                        stream.write_all(reply.as_bytes())?;
                        break;
                    }
                }
                Ok(())
            })
            .await??;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (served, output) =
        tokio::time::timeout(timeout, async { tokio::join!(serve, cmd.output()) }).await?;
    served?;
    let output = output?;
    assert!(output.status.success(), "{output:?}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(feature = "redis-cache")]
#[tokio::test]
async fn redis_list_reads_only_matching_payloads() -> anyhow::Result<()> {
    let rows = redis_report(
        &["list", "--domain", "*.test"],
        vec![
            vec![("PING", "+PONG\r\n")],
            vec![
                (
                    "SCAN 0 MATCH urx:meta:* COUNT 500",
                    "*2\r\n:0\r\n*3\r\n+urx:meta:k\r\n+urx:meta:a\r\n+urx:meta:k\r\n",
                ),
                (
                    "GET urx:meta:a",
                    "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"omit.example\"}\r\n",
                ),
                (
                    "GET urx:meta:k",
                    "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"a.test\"}\r\n",
                ),
                (
                    "GET urx:cache:k",
                    "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"urls\":[\"a\",\"b\"]}\r\n",
                ),
            ],
        ],
    )
    .await?;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["domain"], "a.test");
    assert_eq!(rows[0]["urls"], 2);
    Ok(())
}

#[cfg(feature = "redis-cache")]
#[tokio::test]
async fn redis_dry_runs_only_read_metadata() -> anyhow::Result<()> {
    for action in [
        &["prune", "--dry-run"][..],
        &["drop", "--dry-run", "*.test"],
    ] {
        let report = redis_report(
            action,
            vec![
                vec![("PING", "+PONG\r\n")],
                vec![
                    (
                        "SCAN 0 MATCH urx:meta:* COUNT 500",
                        "*2\r\n:0\r\n*2\r\n+urx:meta:k\r\n+urx:meta:k\r\n",
                    ),
                    (
                        "GET urx:meta:k",
                        "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"a.test\",\"baseline\":true}\r\n",
                    ),
                ],
            ],
        )
        .await?;
        assert_eq!(report["would_delete"], 1);
    }
    Ok(())
}

#[cfg(feature = "redis-cache")]
#[tokio::test]
async fn redis_drop_checks_the_payload_only_during_deletion() -> anyhow::Result<()> {
    let scan = (
        "SCAN 0 MATCH urx:meta:* COUNT 500",
        "*2\r\n:0\r\n*1\r\n+urx:meta:k\r\n",
    );
    let meta = (
        "GET urx:meta:k",
        "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"a.test\"}\r\n",
    );
    let report = redis_report(
        &["drop", "a.test"],
        vec![
            vec![("PING", "+PONG\r\n")],
            vec![scan, meta],
            vec![scan, meta, ("GET urx:cache:k", "$-1\r\n")],
            vec![("DEL urx:cache:k urx:meta:k", ":1\r\n")],
        ],
    )
    .await?;
    assert_eq!(report["dropped"], 1);
    assert_eq!(report["domains"][0]["entries"], 1);
    Ok(())
}

#[test]
fn previews_use_existing_settings_without_creating_default_files() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let preview = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let out = Command::new(env!("CARGO_BIN_EXE_urx"))
            .env("HOME", home)
            .env("APPDATA", home)
            .current_dir(home)
            .args(["cache", "-f", "json"])
            .args(args)
            .output()?;
        anyhow::ensure!(out.status.success(), "{out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    for args in [&["prune", "--dry-run"][..], &["drop", "*", "--dry-run"]] {
        assert_eq!(preview(args)?["would_delete"], 0);
        assert!(std::fs::read_dir(home)?.next().is_none());
    }
    let config_dir = home.join(if cfg!(windows) { "urx" } else { ".config/urx" });
    std::fs::create_dir_all(&config_dir)?;
    std::fs::write(config_dir.join("config.toml"), "[cache]\ncache_ttl = 42\n")?;
    assert_eq!(preview(&["prune", "--dry-run"])?["ttl_seconds"], 42);
    Ok(())
}

#[cfg(feature = "redis-cache")]
#[tokio::test]
async fn redis_prune_deletes_only_expired_entries_including_baselines() -> anyhow::Result<()> {
    let scan = (
        "SCAN 0 MATCH urx:meta:* COUNT 500",
        "*2\r\n:0\r\n*2\r\n+urx:meta:a\r\n+urx:meta:b\r\n",
    );
    let expired = (
        "GET urx:meta:a",
        "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"a.test\",\"baseline\":true}\r\n",
    );
    let fresh = (
        "GET urx:meta:b",
        "+{\"timestamp\":\"2999-01-01T00:00:00Z\",\"domain\":\"b.test\"}\r\n",
    );
    let report = redis_report(
        &["prune"],
        vec![
            vec![("PING", "+PONG\r\n")],
            vec![scan, expired, fresh],
            vec![
                scan,
                expired,
                ("GET urx:cache:a", "$-1\r\n"),
                fresh,
                ("GET urx:cache:b", "$-1\r\n"),
            ],
            vec![("DEL urx:cache:a urx:meta:a", ":2\r\n")],
        ],
    )
    .await?;
    assert_eq!(report["pruned"], 1);
    assert_eq!(report["remaining"], 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn preview_distinguishes_unavailable_home_from_invalid_config_directory() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_urx"));
    cmd.current_dir(home.path()).env_remove("HOME").args([
        "cache",
        "prune",
        "--dry-run",
        "-f",
        "json",
    ]);
    let result = cmd.output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(!home.path().join(".urx").exists());
    std::fs::write(home.path().join(".config"), "unchanged")?;
    let result = cmd.env("HOME", home.path()).output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Failed to check"));
    assert_eq!(
        std::fs::read_to_string(home.path().join(".config"))?,
        "unchanged"
    );
    Ok(())
}
