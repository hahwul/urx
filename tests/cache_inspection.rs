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
#[tokio::test]
async fn redis_list_uses_the_same_domain_report() -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::Duration;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("redis://{}", listener.local_addr()?);
    let mut cmd = tokio::process::Command::from(cache_command(home, &home.join("missing.db")));
    cmd.kill_on_drop(true).args([
        "--cache-type",
        "redis",
        "--redis-url",
        &url,
        "-f",
        "json",
        "list",
        "--domain",
        "*.test",
    ]);

    // The initial connectivity check and the report use separate connections.
    let timeout = Duration::from_secs(10);
    let serve = async {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await?;
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let mut stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(timeout))?;
                let mut parser = redis::Parser::new();
                loop {
                    let args: Vec<String> =
                        redis::from_redis_value(parser.parse_value(&mut stream)?)?;
                    let (reply, done) = match args[0].as_str() {
                        "CLIENT" => ("+OK\r\n", false),
                        "PING" => ("+PONG\r\n", true),
                        "SCAN" => ("*2\r\n:0\r\n*1\r\n+urx:meta:k\r\n", false),
                        "GET" if args[1] == "urx:meta:k" => (
                            "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"domain\":\"a.test\"}\r\n",
                            false,
                        ),
                        "GET" if args[1] == "urx:cache:k" => (
                            "+{\"timestamp\":\"2020-01-01T00:00:00Z\",\"urls\":[\"a\",\"b\"]}\r\n",
                            true,
                        ),
                        _ => anyhow::bail!("Unexpected Redis command {args:?}"),
                    };
                    stream.write_all(reply.as_bytes())?;
                    if done {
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
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(rows[0]["domain"], "a.test");
    assert_eq!(rows[0]["urls"], 2);
    Ok(())
}
