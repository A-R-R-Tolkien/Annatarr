use std::{fs, path::Path, process::Command};

fn cli(dir: &Path, args: &[&str], success: bool) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_annatarr"))
        .current_dir(dir)
        .env("PATH", "")
        .arg("config")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        result.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn init_validate_and_show() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    cli(root, &["init"], true);
    assert!(root.join("config.toml").exists());
    assert!(!root.join("data").exists());
    cli(root, &["init"], false);
    assert!(cli(root, &["validate"], true).contains("config.toml"));
    let json = cli(root, &["show"], true);
    assert!(json.contains("TMDB_API_KEY"));
    assert!(json.contains("/downloads"));
    assert!(!json.contains("https://example.com"));
}

#[test]
fn validation_rejects_invalid_toml_and_inline_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for invalid in [
        "[app]\ndry_run = 1",
        "[app]\nlog_level = \"unknown\"",
        "[clients.sabnzbd]\nurl = \"http://localhost\"\napi_key = \"inline\"",
    ] {
        fs::write(root.join("config.toml"), invalid).unwrap();
        cli(root, &["validate"], false);
    }

    let custom = root.join("custom.toml");
    fs::write(&custom, include_str!("../../../config.example.toml")).unwrap();
    assert!(cli(root, &["validate", "--config", "custom.toml"], true).contains("custom.toml"));
}
