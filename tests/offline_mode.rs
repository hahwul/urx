use std::net::TcpListener;
use std::process::Command;

fn urx(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_urx"));
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("APPDATA", dir)
        .env_remove("URX_NOTIFY_URL")
        .args(["--offline", "--no-progress", "--no-color"]);
    cmd
}

#[test]
fn offline_requires_file_input_and_rejects_cache_dispatch() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    for (args, expected) in [(&[][..], "--files"), (&["cache", "stats"][..], "cache")] {
        let result = urx(dir.path()).args(args).output()?;
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr)?;
        assert!(
            error.contains("--offline") && error.contains(expected),
            "{error}"
        );
    }
    Ok(())
}

#[test]
fn offline_rejects_http_options_before_reading_input_or_writing_output() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let output = dir.path().join("existing.txt");
    std::fs::write(&output, "keep")?;
    std::fs::write(
        dir.path().join("settings.toml"),
        "[testing]\nextract_links = true\n",
    )?;
    for (flags, conflict) in [
        (&["--check-status"][..], "--check-status"),
        (&["--check-title"][..], "--check-title"),
        (&["--include-status", "200"][..], "--include-status"),
        (&["--exclude-status", "404"][..], "--exclude-status"),
        (&["--extract-links"][..], "--extract-links"),
        (&["--extract-js-endpoints"][..], "--extract-js-endpoints"),
        (&["--archive-body"][..], "--archive-body"),
        (&["--expand-specs"][..], "--expand-specs"),
        (&["-c", "settings.toml"][..], "--extract-links"),
    ] {
        let result = urx(dir.path())
            .args(["--files", "missing.txt", "-o", "existing.txt"])
            .args(flags)
            .output()?;
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr)?;
        assert!(
            error.contains("--offline") && error.trim_end().ends_with(conflict),
            "{error}"
        );
        assert!(!error.contains("missing.txt"), "{error}");
        assert_eq!(std::fs::read_to_string(&output)?, "keep");
    }
    Ok(())
}

#[test]
fn offline_blocks_configured_webhooks_unless_explicitly_disabled() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let url = format!("http://{}/private-hook", listener.local_addr()?);
    std::fs::write(dir.path().join("urls.txt"), "https://example.org/a\n")?;
    std::fs::write(
        dir.path().join("settings.toml"),
        format!("[notify]\nurl = '{url}'\n"),
    )?;
    std::fs::write(
        dir.path().join("keys.toml"),
        format!("notify_url = '{url}'\n"),
    )?;
    for flags in [
        &["--notify", url.as_str()][..],
        &["-c", "settings.toml"][..],
        &["--provider-config", "keys.toml"][..],
        &[][..],
    ] {
        let mut cmd = urx(dir.path());
        cmd.args(["--files", "urls.txt", "--timeout", "1"])
            .args(flags);
        if flags.is_empty() {
            cmd.env("URX_NOTIFY_URL", &url);
        }
        let result = cmd.output()?;
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr)?;
        assert!(error.contains("--notify-on never"), "{error}");
        assert!(!error.contains("private-hook"));
        let allowed = cmd.args(["--notify-on", "never"]).output()?;
        assert!(
            allowed.status.success(),
            "{}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        assert_eq!(
            String::from_utf8(allowed.stdout)?.trim(),
            "https://example.org/a"
        );
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn offline_ignores_unused_http_headers_and_does_not_echo_them() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("urls.txt"), "https://example.org/a\n")?;
    std::fs::write(
        dir.path().join("config.toml"),
        "[network]\nheader = ['private-test-value']\n",
    )?;
    let output = urx(dir.path())
        .args(["-c", "config.toml", "--files", "urls.txt", "-v"])
        .output()?;
    let error = String::from_utf8(output.stderr)?;
    assert!(!error.contains("private-test-value"));
    assert!(output.status.success(), "{error}");
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        "https://example.org/a"
    );
    Ok(())
}
