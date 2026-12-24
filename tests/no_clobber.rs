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
    for args in [vec![], vec!["-o", "result.txt", "--output-dir", "split"]] {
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
