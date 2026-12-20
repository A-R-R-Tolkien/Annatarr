//! Host-managed metadata credentials. Only status can be returned to clients.
use crate::{
    plugin::{CredentialAttachment, EffectiveCredential},
    secrets::SecretString,
};
use anyhow::{Result, ensure};
use std::{io::Write, path::Path};

pub(crate) const PROXY: &str = "metadata-proxy.invalid";

pub(crate) fn proxy_base(raw: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(raw)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid metadata proxy base URL"
    );
    if !url.path().ends_with('/') {
        url.path_segments_mut().unwrap().push("");
    }
    Ok(url)
}

pub(crate) const HOST: &str = "api.themoviedb.org";
const FILE: &str = "tmdb.secret";

#[derive(serde::Serialize, serde::Deserialize)]
pub struct TmdbStatus {
    pub saved: bool,
    pub consumers: Vec<String>,
    pub external: Vec<String>,
}

pub(crate) fn credential(value: &str) -> Result<EffectiveCredential> {
    let value = value.trim();
    ensure!(
        (16..=4096).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-=".contains(&b)),
        "invalid credential format"
    );
    let attach = if value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        CredentialAttachment::QueryParam("api_key".into())
    } else {
        CredentialAttachment::Bearer
    };
    Ok(EffectiveCredential {
        attach,
        secret: SecretString::new(value),
    })
}

pub(crate) fn read(dir: &Path) -> Result<Option<EffectiveCredential>> {
    let path = dir.join(FILE);
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    ensure!(
        meta.is_file() && meta.len() <= 4096,
        "invalid tmdb.secret file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "tmdb.secret requires owner-only permissions"
        );
    }
    credential(&std::fs::read_to_string(path)?).map(Some)
}

pub(crate) fn persist(dir: &Path, value: Option<&EffectiveCredential>) -> Result<()> {
    let path = dir.join(FILE);
    if let Some(value) = value {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(value.secret.expose().as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
    } else if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e.into());
        }
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
pub enum TmdbResult {
    Saved,
    Removed,
    Rejected,
    Unavailable,
    Disabled,
}
