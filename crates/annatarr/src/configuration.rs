use annatarr_core::config::Config;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const EXAMPLE: &str = include_str!("../../../config.example.toml");

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Write an example config.toml without initializing a database.
    Init,
    /// Check types and runtime policy without resolving credentials.
    Validate,
    /// Print effective settings as JSON with URLs redacted.
    Show,
}

pub fn default_path() -> PathBuf {
    "config.toml".into()
}

pub fn run(cmd: &ConfigCmd, path: Option<&Path>) -> Result<()> {
    let path = path.map(Path::to_owned).unwrap_or_else(default_path);
    match cmd {
        ConfigCmd::Init => init(&path),
        ConfigCmd::Validate => {
            Config::from_file(&path)?;
            println!("Valid configuration: {}", path.display());
            Ok(())
        }
        ConfigCmd::Show => {
            let cfg = Config::from_file(&path).map_err(|_| {
                anyhow::anyhow!("invalid configuration. Run config validate for details")
            })?;
            let mut json = serde_json::to_value(cfg)?;
            redact(&mut json);
            println!("{}", serde_json::to_string_pretty(&json)?);
            Ok(())
        }
    }
}

fn redact(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::Object(fields) => {
            for (key, v) in fields {
                if key == "settings" && v.is_object() {
                    *v = Value::String("[REDACTED]".into());
                    continue;
                }
                if matches!(
                    key.as_str(),
                    "url" | "source" | "password" | "secret" | "token" | "api_key" | "pinned_key"
                ) && v.is_string()
                {
                    *v = Value::String("[REDACTED]".into());
                } else {
                    redact(v);
                }
            }
        }
        _ => (),
    }
}

pub fn init(path: &Path) -> Result<()> {
    ensure!(
        path.extension().is_some_and(|s| s == "toml"),
        "use a .toml filename"
    );
    install(path, EXAMPLE)
}

fn install(path: &Path, content: &str) -> Result<()> {
    ensure!(!path.exists(), "{} already exists", path.display());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix("annatarr")
        .suffix(".toml")
        .tempfile_in(parent)?;
    temp.write_all(content.as_bytes())?;
    let _ = Config::from_file(temp.path())?;
    temp.persist_noclobber(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    println!("Created {}", path.display());
    Ok(())
}
