//! Preserve the exact encoded info dictionary, including binary piece strings.
use anyhow::{Context, Result, ensure};
use sha1::{Digest, Sha1};
use sha2::Sha256;

pub(super) fn magnet_hash(uri: &str) -> Result<String> {
    let mut v2 = None;
    for (key, value) in url::Url::parse(uri)?.query_pairs() {
        if !key.eq_ignore_ascii_case("xt") {
            continue;
        }
        let value = value.to_ascii_lowercase();
        if let Some(hash) = value.strip_prefix("urn:btih:") {
            if hash.len() == 32 {
                return Ok(hex::encode(
                    data_encoding::BASE32_NOPAD.decode(hash.to_ascii_uppercase().as_bytes())?,
                ));
            }
            if hash.len() == 40 && hex::decode(hash).is_ok() {
                return Ok(hash.into());
            }
        }
        if let Some(hash) = value.strip_prefix("urn:btmh:1220")
            && hash.len() == 64
            && hex::decode(hash).is_ok()
        {
            v2 = Some(hash[..40].to_string());
        }
    }
    v2.context("magnet lacks a supported torrent identifier")
}

fn string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = input.iter().position(|&b| b == b':')?;
    let len = std::str::from_utf8(&input[..end])
        .ok()?
        .parse::<usize>()
        .ok()?;
    let (value, rest) = input[end + 1..].split_at_checked(len)?;
    *input = rest;
    Some(value)
}

fn skip(input: &mut &[u8], depth: usize) -> Option<()> {
    if depth > 64 {
        return None;
    }
    match input.first()? {
        b'd' | b'l' => {
            let dict = input[0] == b'd';
            *input = &input[1..];
            while *input.first()? != b'e' {
                if dict {
                    string(input)?;
                }
                skip(input, depth + 1)?;
            }
            *input = &input[1..];
        }
        b'i' => {
            let end = input.iter().position(|&b| b == b'e')?;
            std::str::from_utf8(&input[1..end])
                .ok()?
                .parse::<i64>()
                .ok()?;
            *input = &input[end + 1..];
        }
        _ => {
            string(input)?;
        }
    }
    Some(())
}

fn field<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut input = dict.strip_prefix(b"d")?;
    while *input.first()? != b'e' {
        let name = string(&mut input)?;
        let start = input;
        skip(&mut input, 0)?;
        if name == key {
            return Some(&start[..start.len() - input.len()]);
        }
    }
    None
}

pub(super) fn torrent_hash(bytes: &[u8]) -> Result<String> {
    let info = field(bytes.trim_ascii_start(), b"info").context("missing torrent info")?;
    ensure!(info.starts_with(b"d"), "invalid torrent info");
    if field(info, b"meta version") == Some(b"i2e") && field(info, b"pieces").is_none() {
        return Ok(hex::encode(&<Sha256 as sha2::Digest>::digest(info)[..20]));
    }
    Ok(hex::encode(Sha1::digest(info)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_dictionary_and_magnet() {
        let expected = hex::encode(Sha1::digest(b"d4:name3:fooe"));
        assert_eq!(
            torrent_hash(b"d7:comment4:info4:infod4:name3:fooee").unwrap(),
            expected
        );
        assert_eq!(
            magnet_hash(&format!(
                "magnet:?xt=urn%3Abtih%3A{}",
                expected.to_uppercase()
            ))
            .unwrap(),
            expected
        );
        assert_eq!(
            magnet_hash("magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "0".repeat(40)
        );
        assert!(torrent_hash(b"d4:infod4:name999:x").is_err());
        assert!(magnet_hash("magnet:?dn=test").is_err());
    }
}
