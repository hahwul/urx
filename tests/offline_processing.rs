use std::process::Command;

#[test]
fn normalization_keeps_raw_query_tokens_and_empty_query_rules() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("urls.txt");
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "")?;
    std::fs::write(
        &input,
        concat!(
            "https://example.com/a/?b=2&a=1\n",
            "https://example.com/a?a=1&b=2\n",
            "https://example.com/b?flag&q=a+b#frag\n",
            "https://example.com/c?z=%26%3D\n",
            "https://example.com/empty?&&\n",
            "https://example.com/\n",
        ),
    )?;
    for (view, expected) in [
        (
            None,
            concat!(
                "https://example.com/\n",
                "https://example.com/a?a=1&b=2\n",
                "https://example.com/b?flag&q=a+b#frag\n",
                "https://example.com/c?z=%26%3D\n",
                "https://example.com/empty\n",
            ),
        ),
        (Some("--show-only-param"), "a=1&b=2\nflag&q=a+b\nz=%26%3D\n"),
        (Some("--show-only-host"), "example.com\n"),
        (Some("--show-only-path"), "/a\n/b\n/c\n/empty\n"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_urx"));
        command
            .arg("--config")
            .arg(&config)
            .arg("--files")
            .arg(&input)
            .args([
                "--normalize-url",
                "--no-progress",
                "--no-color",
                "--no-cache",
            ])
            .env("HOME", dir.path())
            .env("APPDATA", dir.path())
            .env_remove("URX_NOTIFY_URL");
        if let Some(view) = view {
            command.arg(view);
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout)?, expected, "{view:?}");
    }
    Ok(())
}
