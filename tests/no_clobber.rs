use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn urx(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_urx"));
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("APPDATA", dir)
        .env_remove("URX_NOTIFY_URL")
        .args([
            "--config",
            "config.toml",
            "--files",
            "input.txt",
            "--silent",
        ]);
    cmd
}

#[test]
fn no_clobber_protects_configured_output_and_preserves_default_overwrite() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("config.toml"),
        "[output]\noutput = 'result.txt'\n",
    )?;
    fs::write(root.join("input.txt"), "https://example.com/new\n")?;
    let path = root.join("result.txt");
    fs::write(&path, b"previous\0data")?;

    let result = urx(root).arg("--no-clobber").output()?;
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("--no-clobber") && error.contains("result.txt"),
        "{error}"
    );
    assert_eq!(fs::read(&path)?, b"previous\0data");

    let early = urx(root)
        .args(["--files", "missing.txt", "--no-clobber"])
        .output()?;
    assert!(!early.status.success());
    let error = String::from_utf8_lossy(&early.stderr);
    assert!(
        error.contains("--no-clobber") && !error.contains("missing.txt"),
        "{error}"
    );

    assert!(urx(root).output()?.status.success());
    assert_eq!(fs::read(&path)?, b"https://example.com/new\n");
    Ok(())
}

#[test]
fn only_one_process_can_create_the_same_output() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    fs::write(root.join("input.txt"), "https://example.com/new\n")?;
    let mut cmd = urx(root);
    cmd.args(["--no-clobber", "-o", "result.txt"])
        .stderr(Stdio::piped());
    let first = cmd.spawn()?;
    let second = cmd.spawn()?;
    let a = first.wait_with_output()?;
    let b = second.wait_with_output()?;
    assert_ne!(a.status.success(), b.status.success(), "{a:?} {b:?}");
    assert_eq!(
        fs::read(root.join("result.txt"))?,
        b"https://example.com/new\n"
    );
    Ok(())
}

#[test]
fn no_clobber_requires_a_single_output_before_writing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    fs::write(root.join("input.txt"), "https://example.com/new\n")?;
    for args in [
        vec![],
        vec!["-o", "result.txt", "--output-dir", "split"],
        vec!["-o", "result.txt/"],
        vec!["-o", "result.txt/."],
    ] {
        let result = urx(root).arg("--no-clobber").args(args).output()?;
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("--no-clobber"),
            "{error}"
        );
    }
    assert!(!root.join("result.txt").exists());
    assert!(!root.join("split").exists());
    Ok(())
}

#[test]
fn no_clobber_rejects_internal_output_collisions_before_creating_files() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    let missing = urx(root)
        .args(["--no-clobber", "-o", "missing/out.txt"])
        .output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--no-clobber"));
    for path in ["archive", "archive/index.jsonl"] {
        let result = urx(root)
            .args([
                "--no-clobber",
                "-o",
                path,
                "--archive-body",
                "--archive-body-dir",
            ])
            .arg(root.join("archive"))
            .output()?;
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("--no-clobber"),
            "{error}"
        );
        assert!(!root.join("archive").exists());
    }
    // No targets. The collision must fail before reading stdin or creating a cache.
    let result = Command::new(env!("CARGO_BIN_EXE_urx"))
        .current_dir(root)
        .env("HOME", root)
        .env("APPDATA", root)
        .args([
            "-c",
            "config.toml",
            "--no-clobber",
            "-o",
            "data.db",
            "--cache-path",
            "./data.db",
        ])
        .output()?;
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success() && error.contains("--no-clobber"),
        "{error}"
    );
    assert!(!root.join("data.db").exists());

    // File input skips SQLite. An inactive cache setting must not reserve a name.
    fs::write(root.join("input.txt"), "https://example.org/\n")?;
    let local = urx(root)
        .args([
            "--offline",
            "--no-clobber",
            "-o",
            "local.txt",
            "--cache-path",
            "local.txt",
        ])
        .output()?;
    assert!(local.status.success(), "{local:?}");
    assert_eq!(fs::read(root.join("local.txt"))?, b"https://example.org/\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn no_clobber_preserves_dangling_symlinks() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    fs::write(root.join("input.txt"), "https://example.org/\n")?;
    let link = root.join("link");
    std::os::unix::fs::symlink("absent", &link)?;
    let result = urx(root).args(["--no-clobber", "-o", "link"]).output()?;
    assert!(!result.status.success());
    assert!(link.is_symlink());
    assert!(!root.join("absent").exists());
    Ok(())
}

#[test]
fn protected_output_can_share_a_new_directory_with_the_archive_index() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    fs::write(root.join("input.txt"), "https://example.org/\n")?;
    let result = urx(root)
        .args([
            "--no-clobber",
            "-o",
            "archive/result.txt",
            "--archive-body",
            "--archive-body-dir",
            "archive",
        ])
        .output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(root.join("archive/index.jsonl").is_file());
    assert_eq!(
        fs::read(root.join("archive/result.txt"))?,
        b"https://example.org/\n"
    );
    Ok(())
}

#[test]
fn no_clobber_rejects_cache_commands_without_creating_output() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let result = Command::new(env!("CARGO_BIN_EXE_urx"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("APPDATA", dir.path())
        .args(["--no-clobber", "-o", "results", "cache", "stats"])
        .output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--no-clobber"));
    assert!(!dir.path().join("results").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn no_clobber_reports_an_unusable_parent_without_touching_input() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "")?;
    fs::write(root.join("regular-file"), "keep")?;
    let result = urx(root)
        .args(["--no-clobber", "-o", "regular-file/output"])
        .output()?;
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("Failed to check output file") && !error.contains("input.txt"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(root.join("regular-file"))?, "keep");
    Ok(())
}
