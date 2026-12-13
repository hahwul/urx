use std::process::Command;

#[test]
fn verbose_diagnostics_do_not_break_result_formats() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let urls = dir.path().join("urls.txt");
    let config = dir.path().join("config.toml");
    std::fs::write(&urls, "https://example.com/a\n")?;
    std::fs::write(&config, "")?;

    for (format, expected) in [
        ("plain", "https://example.com/a\n"),
        ("json", "[{\"url\":\"https://example.com/a\"}\n]\n"),
        ("jsonl", "{\"url\":\"https://example.com/a\"}\n"),
        ("csv", "url\nhttps://example.com/a\n"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_urx"))
            .arg("--config")
            .arg(&config)
            .args(["--verbose", "--format", format, "--files"])
            .arg(&urls)
            .env("HOME", dir.path())
            .env("APPDATA", dir.path())
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{format}: {stderr}");
        assert_eq!(String::from_utf8(output.stdout)?, expected, "{format}");
        assert!(stderr.contains("Read 1 URLs from file"), "{stderr}");
    }
    Ok(())
}

#[test]
fn cli_rejects_unknown_output_formats_as_usage_errors() {
    let home = tempfile::tempdir().expect("temporary home should be created");
    let output = Command::new(env!("CARGO_BIN_EXE_urx"))
        .args(["--completions", "zsh", "-f", "xml"])
        .env("HOME", home.path())
        .output()
        .expect("urx should run");

    assert_eq!(output.status.code(), Some(2));

    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("invalid value 'xml'"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("possible values: plain, json, jsonl, csv, wordlist"),
        "valid formats should be listed: {stderr}"
    );
}

#[test]
fn invalid_output_format_in_config_still_warns() {
    let home = tempfile::tempdir().expect("temporary home should be created");
    let config_path = home.path().join("config.toml");
    std::fs::write(&config_path, "[output]\nformat = \"yaml\"\n")
        .expect("temporary config should be written");

    // `cache stats` applies the config and exits without contacting providers.
    // Its default cache path also lives under the temporary HOME and is only
    // checked for existence by this read-only subcommand.
    let output = Command::new(env!("CARGO_BIN_EXE_urx"))
        .arg("--config")
        .arg(&config_path)
        .args(["cache", "stats"])
        .env("HOME", home.path())
        .output()
        .expect("urx should run");

    assert!(
        output.status.success(),
        "cache stats should finish: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains(
            "Ignoring [output].format=\"yaml\" in config: expected plain, json, jsonl, csv, or wordlist"
        ),
        "invalid configured formats should still warn: {stderr}"
    );
}

#[test]
fn per_host_output_does_not_overwrite_the_aggregate() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let urls = dir.path().join("urls.txt");
    let config = dir.path().join("config.toml");
    let out = dir.path().join("out");
    let host_file = out.join("example.com.txt");
    let input = "https://example.com/a\nhttps://other.test/b\n";
    std::fs::write(&urls, input)?;
    std::fs::write(&config, "")?;
    std::fs::create_dir(&out)?;
    let hardlink = dir.path().join("aggregate.txt");
    std::fs::write(&host_file, "previous output")?;
    std::fs::hard_link(&host_file, &hardlink)?;

    for aggregate in [&host_file, &hardlink] {
        let output = Command::new(env!("CARGO_BIN_EXE_urx"))
            .arg("--config")
            .arg(&config)
            .arg("--files")
            .arg(&urls)
            .arg("--output")
            .arg(aggregate)
            .arg("--output-dir")
            .arg(&out)
            .env("HOME", dir.path())
            .env("APPDATA", dir.path())
            .output()?;

        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("would overwrite --output"), "{stderr}");
        assert!(stderr.contains("example.com.txt"), "{stderr}");
        assert_eq!(std::fs::read_to_string(aggregate)?, input);
        assert_eq!(
            std::fs::read_to_string(out.join("other.test.txt"))?,
            "https://other.test/b\n"
        );
        std::fs::remove_file(out.join("other.test.txt"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_final_flush_fails_the_command() -> anyhow::Result<()> {
    // This row fits entirely in the buffer. Only the final flush hits ENOSPC.
    let dir = tempfile::tempdir()?;
    let urls = dir.path().join("urls.txt");
    let config = dir.path().join("config.toml");
    std::fs::write(&urls, "https://example.com/a\n")?;
    std::fs::write(&config, "")?;

    let output = Command::new(env!("CARGO_BIN_EXE_urx"))
        .arg("--config")
        .arg(config)
        .arg("--files")
        .arg(urls)
        .args(["--output", "/dev/full", "--verbose"])
        .env("HOME", dir.path())
        .output()?;

    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Failed to write to output file"),
        "{stderr}"
    );
    assert!(!stderr.contains("Results written to"), "{stderr}");
    Ok(())
}
