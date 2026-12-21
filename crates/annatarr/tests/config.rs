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
fn config_round_trip_and_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let toml = include_str!("../../../config.example.toml");
    fs::write(root.join("config.toml"), toml).unwrap();
    assert!(cli(root, &["validate"], true).contains("config.toml"));
    let before = cli(root, &["show"], true);
    cli(root, &["migrate"], true);
    assert_eq!(fs::read_to_string(root.join("config.toml")).unwrap(), toml);
    assert!(cli(root, &["validate"], true).contains("config.pkl"));
    assert_eq!(before, cli(root, &["show"], true));
    cli(root, &["migrate"], false);
    cli(root, &["init"], false);
    fs::write(
        root.join("config.pkl"),
        "amends \"config/annatarr.pkl\"\napp { dry_run = 1 }",
    )
    .unwrap();
    cli(root, &["validate"], false);
    cli(root, &["validate", "--config", "config.toml"], true);
}

#[test]
fn init_and_policy_checks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    cli(root, &["init"], true);
    assert!(root.join("config/annatarr.pkl").exists());
    assert!(!root.join("data").exists());
    let json = cli(root, &["show"], true);
    assert!(json.contains("SAB_API_KEY"));
    assert!(!json.contains("https://example.com"));
    for invalid in [
        r#"app { dry_run = read("env:HOME") == "" }"#,
        r#"app { data_dir = read("file:config/annatarr.pkl") }"#,
        r#"app { log_level = "unknown" }"#,
        r#"clients { sabnzbd = new { url = "http://localhost"; api_key = "inline" } }"#,
    ] {
        fs::write(
            root.join("config.pkl"),
            format!("amends \"config/annatarr.pkl\"\n{invalid}"),
        )
        .unwrap();
        cli(root, &["validate"], false);
    }
}

#[test]
fn escaped_literals_survive_migration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("config.toml"),
        r#"[app]
data_dir = 'data/"test"/\(read("env:HOME"))'
"#,
    )
    .unwrap();
    cli(root, &["migrate"], true);
    assert_eq!(
        cli(root, &["show"], true),
        cli(root, &["show", "--config", "config.toml"], true)
    );
}

#[test]
fn pkl_imports_stay_inside_config_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("settings");
    fs::create_dir(&root).unwrap();
    cli(&root, &["init"], true);
    let schema = root.join("config/annatarr.pkl");
    let outside = dir.path().join("outside.pkl");
    fs::rename(&schema, &outside).unwrap();
    let config = root.join("config.pkl");
    let source = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        source.replace("config/annatarr.pkl", "../outside.pkl"),
    )
    .unwrap();
    cli(&root, &["validate"], false);

    #[cfg(unix)]
    {
        fs::write(&config, source).unwrap();
        std::os::unix::fs::symlink(outside, schema).unwrap();
        cli(&root, &["validate"], false);
    }
}
