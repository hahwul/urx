use rusqlite::Connection;
use std::path::Path;
use std::process::Command;

fn run(home: &Path, cache_path: &Path, action: &[&str]) -> anyhow::Result<serde_json::Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_urx"))
        .arg("--config")
        .arg(home.join("config.toml"))
        .arg("--cache-path")
        .arg(cache_path)
        .args(["cache", "-f", "json"])
        .args(action)
        .env("HOME", home)
        .env("APPDATA", home)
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
