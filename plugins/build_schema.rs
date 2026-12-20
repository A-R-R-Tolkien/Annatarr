// Shared by the bundled plugins. Only quoted strings and checked primitives
// enter generated Rust. Installation needs neither Pkl nor schema source files.
use serde_json::Value;
use std::{env, fs, path::Path, process::Command};

fn text(value: &Value) -> String {
    format!("{:?}.to_owned()", value.as_str().expect("schema string"))
}
fn optional(value: &Value) -> String {
    if value.is_null() {
        "None".into()
    } else {
        format!("Some({})", text(value))
    }
}
fn main() {
    for file in ["../schema.pkl", "../build_schema.rs", "schema"] {
        println!("cargo:rerun-if-changed={file}");
    }
    let output = Command::new("pkl")
        .args([
            "eval",
            "--no-project",
            "--settings",
            "pkl:settings",
            "--root-dir",
            "..",
            "--allowed-modules",
            "file:,pkl:",
            "--allowed-resources",
            "^prop:pkl[.]outputFormat$",
            "-t",
            "10",
            "-f",
            "json",
            "schema/media.pkl",
        ])
        .output()
        .expect("install the Pkl CLI to build plugins");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let spec: Value = serde_json::from_slice(&output.stdout).expect("schema JSON");
    let list = |key: &str| spec[key].as_array().expect("schema list");
    let fields=list("fields").iter().map(|f|format!(
        "FieldDef{{name:{},label:{},kind:{},required:{},searchable:{},group:{},widget:{}}},",
        text(&f["name"]),text(&f["label"]),text(&f["kind"]),f["required"].as_bool().unwrap(),
        f["searchable"].as_bool().unwrap(),optional(&f["group"]),optional(&f["widget"])
    )).collect::<String>();
    let qualities = list("qualities")
        .iter()
        .map(|q| {
            format!(
                "QualityDef{{label:{},rank:{}}},",
                text(&q["label"]),
                q["rank"].as_u64().unwrap()
            )
        })
        .collect::<String>();
    let hierarchy = list("hierarchy")
        .iter()
        .map(text)
        .collect::<Vec<_>>()
        .join(",");
    let generated=format!("
        fn describe() -> MediaSchema {{
            MediaSchema {{ media_type:{},display_name:{},fields:vec![{fields}],qualities:vec![{qualities}] }}
        }}
        fn describe_hierarchy() -> Vec<String> {{ vec![{hierarchy}] }}
        fn describe_ui() -> String {{ {:?}.to_owned() }}
        fn describe_settings() -> String {{ {:?}.to_owned() }}
    ",text(&spec["media_type"]),text(&spec["display_name"]),spec["ui"].to_string(),spec["settings"].to_string());
    let generated = format!("macro_rules! embedded_schema {{ () => {{ {generated} }} }}");
    fs::write(
        Path::new(&env::var_os("OUT_DIR").unwrap()).join("schema.rs"),
        generated,
    )
    .unwrap();
}
