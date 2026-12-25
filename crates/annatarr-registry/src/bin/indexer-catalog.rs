//! Convert evaluated Pkl JSON on stdin to a bundled or signed catalog.
use annatarr_registry::indexers::Bundle;
use anyhow::{Result, bail};
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let catalog: Bundle = serde_json::from_reader(io::stdin().lock())?;
    let (path, data, public) = match args.as_slice() {
        [mode, path] if mode == "embed" => (path, catalog.pack()?, None),
        [mode, path, seed_file] if mode == "sign" => {
            if Path::new(path)
                .canonicalize()
                .ok()
                .is_some_and(|out| Some(out) == Path::new(seed_file).canonicalize().ok())
            {
                bail!("choose an output file distinct from the private seed");
            }
            let (data, key) = catalog.sign(&fs::read_to_string(seed_file)?)?;
            (path, data, Some(key))
        }
        _ => bail!("usage: indexer-catalog embed OUTPUT | sign OUTPUT SEED_FILE"),
    };
    let path = Path::new(path);
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    file.write_all(&data)?;
    file.persist(path)?;
    if let Some(key) = public {
        println!("{key}");
    }
    Ok(())
}
