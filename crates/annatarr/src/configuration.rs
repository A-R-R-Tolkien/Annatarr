use annatarr_core::config::Config;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const SCHEMA: &str = include_str!("../../../config/annatarr.pkl");
const EXAMPLE: &str = include_str!("../../../config.example.pkl");
const TOML: &str = include_str!("../../../config.example.toml");

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Write an example and schema without initializing a database.
    Init,
    /// Check types and runtime policy without resolving credentials.
    Validate,
    /// Print effective settings as JSON with URLs redacted.
    Show,
    /// Convert --config (default config.toml) to Pkl without overwriting files.
    Migrate {
        /// Destination, defaults to the source with a .pkl extension.
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

pub fn default_path() -> PathBuf {
    if Path::new("config.pkl")
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && Path::new("config.toml").exists()
    {
        "config.toml".into()
    } else {
        "config.pkl".into()
    }
}

pub fn run(cmd: &ConfigCmd, path: Option<&Path>) -> Result<()> {
    if let ConfigCmd::Migrate { output } = cmd {
        let src = path.unwrap_or(Path::new("config.toml"));
        let dest = output.clone().unwrap_or_else(|| src.with_extension("pkl"));
        return migrate(src, &dest);
    }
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
        ConfigCmd::Migrate { .. } => unreachable!(),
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
    let content = match path.extension().and_then(|s| s.to_str()) {
        Some("pkl") => EXAMPLE,
        Some("toml") => TOML,
        _ => anyhow::bail!("use a .pkl or .toml filename"),
    };
    install(path, content, None)
}

fn install(path: &Path, content: &str, expected: Option<&Config>) -> Result<()> {
    ensure!(!path.exists(), "{} already exists", path.display());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let pkl = path.extension().is_some_and(|s| s == "pkl");
    if pkl {
        let schema = parent.join("config/annatarr.pkl");
        if !schema.exists() {
            fs::create_dir_all(schema.parent().unwrap())?;
            fs::File::create_new(schema)?.write_all(SCHEMA.as_bytes())?;
        }
    }
    let mut temp = tempfile::Builder::new()
        .prefix("annatarr")
        .suffix(if pkl { ".pkl" } else { ".toml" })
        .tempfile_in(parent)?;
    temp.write_all(content.as_bytes())?;
    let actual = Config::from_file(temp.path())?;
    if let Some(expected) = expected {
        ensure!(
            serde_json::to_value(expected)? == serde_json::to_value(actual)?,
            "migration changed settings, refusing to publish"
        );
    }
    temp.persist_noclobber(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    println!("Created {}", path.display());
    Ok(())
}

fn migrate(src: &Path, dest: &Path) -> Result<()> {
    ensure!(
        src.extension().is_some_and(|s| s == "toml")
            && dest.extension().is_some_and(|s| s == "pkl"),
        "migration requires .toml input and .pkl output"
    );
    let raw = fs::read_to_string(src)?;
    let config = Config::from_toml_str(&raw)?;
    let values: toml::Table = toml::from_str(&raw)?;
    let mut text = String::from("amends \"config/annatarr.pkl\"\n\n");
    for (key, value) in &values {
        text.push_str(&format!(
            "{} = {}\n",
            identifier(key)?,
            literal(value, 0, false)?
        ));
    }
    install(dest, &text, Some(&config))
}

fn identifier(key: &str) -> Result<&str> {
    ensure!(
        !key.is_empty() && key.bytes().all(|c| c.is_ascii_lowercase() || c == b'_'),
        "unsupported TOML key"
    );
    Ok(key)
}

fn quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// Render only typed data. Credential names are mapping keys, never Pkl expressions.
fn literal(value: &toml::Value, depth: usize, mapping: bool) -> Result<String> {
    use toml::Value::*;
    let indent = "  ".repeat(depth);
    let mut out = std::string::String::from("new {\n");
    match value {
        Table(fields) => {
            for (key, val) in fields {
                let name = if mapping {
                    format!("[{}]", quote(key))
                } else {
                    identifier(key)?.to_owned()
                };
                let item = literal(
                    val,
                    depth + 1,
                    !mapping && matches!(key.as_str(), "credentials" | "settings"),
                )?;
                out.push_str(&format!("{indent}  {name} = {item}\n"));
            }
        }
        Array(items) => {
            for item in items {
                out.push_str(&format!("{indent}  {}\n", literal(item, depth + 1, false)?));
            }
        }
        String(s) => return Ok(quote(s)),
        Boolean(b) => return Ok(b.to_string()),
        Integer(n) => return Ok(n.to_string()),
        _ => anyhow::bail!("unsupported TOML value in configuration"),
    }
    Ok(format!("{out}{indent}}}"))
}
