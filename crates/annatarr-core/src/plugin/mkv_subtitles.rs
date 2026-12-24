//! Pure-Rust EBML/Matroska embedded text subtitle extractor (zero ffmpeg).
//!
//! Supports `S_TEXT/UTF8` (`.srt`), `S_TEXT/ASS` (`.ass`), `S_TEXT/SSA` (`.ssa`),
//! and `S_TEXT/WEBVTT` (`.vtt`). Bitmap tracks (`S_HDMV/PGS`, `S_VOBSUB`) and
//! compressed/encrypted tracks with `ContentEncodings` are safely skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;

use super::sidecar::{AssetKind, ExistingSidecar, MAX_SIDECAR_FILE_BYTES, SidecarFile};

const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
const ID_SEGMENT: u64 = 0x1853_8067;
const ID_INFO: u64 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u64 = 0x2AD7B1;
const ID_TRACKS: u64 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u64 = 0xAE;
const ID_TRACK_NUMBER: u64 = 0xD7;
const ID_TRACK_TYPE: u64 = 0x83;
const ID_CODEC_ID: u64 = 0x86;
const ID_CODEC_PRIVATE: u64 = 0x63A2;
const ID_TRACK_NAME: u64 = 0x536E;
const ID_LANGUAGE: u64 = 0x22B59C;
const ID_LANGUAGE_IETF: u64 = 0x22B59D;
const ID_FLAG_FORCED: u64 = 0x55AA;
const ID_FLAG_HI: u64 = 0x55AB;
const ID_CONTENT_ENCODINGS: u64 = 0x6D80;
const ID_CLUSTER: u64 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u64 = 0xE7;
const ID_BLOCK_GROUP: u64 = 0xA0;
const ID_BLOCK: u64 = 0xA1;
const ID_BLOCK_DURATION: u64 = 0x9B;
const ID_SIMPLE_BLOCK: u64 = 0xA3;

const DEFAULT_DURATION_NS: u64 = 2_000_000_000;

#[derive(Debug, Clone)]
struct SubtitleTrack {
    extension: String,
    language: Option<String>,
    qualifiers: Vec<String>,
    codec_private: Vec<u8>,
    cues: Vec<SubtitleCue>,
}

#[derive(Debug, Clone)]
struct SubtitleCue {
    start_ns: u64,
    end_ns: u64,
    payload: Vec<u8>,
}

/// Extracts matching embedded text subtitle tracks from an MKV file.
///
/// Returns `Ok(Vec::new())` for non-MKV files or when no matching tracks exist.
pub fn extract_embedded_subtitles(
    path: &Path,
    requested_languages: &[String],
    existing: &[ExistingSidecar],
) -> Result<Vec<SidecarFile>> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Ok(Vec::new()),
    };
    let file_len = match file.metadata() {
        Ok(m) if m.is_file() && m.len() >= 16 => m.len(),
        _ => return Ok(Vec::new()),
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() || magic != EBML_MAGIC {
        return Ok(Vec::new());
    }

    let wanted_langs: BTreeSet<String> = requested_languages
        .iter()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    let existing_langs: BTreeSet<String> = existing
        .iter()
        .filter(|e| e.kind == AssetKind::Subtitle)
        .filter_map(|e| e.language.as_deref().map(|l| l.to_ascii_lowercase()))
        .collect();

    file.seek(SeekFrom::Start(0))?;
    let mut timestamp_scale_ns: u64 = 1_000_000;
    let mut tracks: BTreeMap<u64, SubtitleTrack> = BTreeMap::new();

    // Locate the first Segment element.
    let seg_bounds = match find_segment(&mut file, file_len) {
        Some(b) => b,
        None => return Ok(Vec::new()),
    };

    let mut pos = seg_bounds.0;
    let seg_end = seg_bounds.1;
    let mut has_scanned_tracks = false;
    let mut selected_any = false;

    while pos < seg_end {
        let Some((id, size_opt, header_len)) = read_element_header(&mut file, pos, seg_end) else {
            break;
        };
        let data_start = pos + header_len;
        let data_end = match size_opt {
            Some(sz) => data_start.saturating_add(sz).min(seg_end),
            None => seg_end,
        };
        if data_end < data_start {
            break;
        }

        match id {
            ID_INFO => {
                if let Some(buf) = read_bounded(&mut file, data_start, data_end, 1024 * 1024)
                    && let Some(scale) = parse_info_timestamp_scale(&buf)
                {
                    timestamp_scale_ns = scale;
                }
            }
            ID_TRACKS => {
                if let Some(buf) = read_bounded(&mut file, data_start, data_end, 4 * 1024 * 1024) {
                    tracks = parse_tracks(&buf, &wanted_langs, &existing_langs);
                    has_scanned_tracks = true;
                    selected_any = !tracks.is_empty();
                    if !selected_any {
                        return Ok(Vec::new());
                    }
                }
            }
            ID_CLUSTER => {
                if has_scanned_tracks && !selected_any {
                    return Ok(Vec::new());
                }
                if selected_any {
                    parse_cluster(
                        &mut file,
                        data_start,
                        data_end,
                        timestamp_scale_ns,
                        &mut tracks,
                    );
                }
            }
            _ => {}
        }

        if size_opt.is_none() && id != ID_CLUSTER {
            break;
        }
        pos = data_end;
    }

    let mut out = Vec::new();
    let mut emitted_lang_ext = BTreeSet::new();
    for track in tracks.into_values() {
        if track.cues.is_empty() {
            continue;
        }
        let dedup_key = (
            track.language.clone().unwrap_or_default(),
            track.extension.clone(),
            track.qualifiers.clone(),
        );
        if !emitted_lang_ext.insert(dedup_key) {
            continue;
        }
        let content = render_track(&track);
        if content.is_empty() || content.len() > MAX_SIDECAR_FILE_BYTES {
            continue;
        }
        out.push(SidecarFile {
            kind: AssetKind::Subtitle,
            language: track.language,
            extension: track.extension,
            qualifiers: track.qualifiers,
            content,
        });
    }
    Ok(out)
}

fn find_segment(file: &mut File, file_len: u64) -> Option<(u64, u64)> {
    let mut pos = 0u64;
    while pos < file_len {
        let (id, size_opt, header_len) = read_element_header(file, pos, file_len)?;
        let data_start = pos + header_len;
        let data_end = match size_opt {
            Some(sz) => data_start.saturating_add(sz).min(file_len),
            None => file_len,
        };
        if id == ID_SEGMENT {
            return Some((data_start, data_end));
        }
        if size_opt.is_none() || data_end <= pos {
            return None;
        }
        pos = data_end;
    }
    None
}

fn read_element_header(file: &mut File, offset: u64, limit: u64) -> Option<(u64, Option<u64>, u64)> {
    if offset >= limit {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let max_read = (limit - offset).min(16) as usize;
    let mut buf = [0u8; 16];
    let n = file.read(&mut buf[..max_read]).ok()?;
    if n < 2 {
        return None;
    }
    let (id, id_len) = decode_vint(&buf[..n], false)?;
    let (size, sz_len) = decode_vint(&buf[id_len..n], true)?;
    let unknown_size = is_unknown_vint(&buf[id_len..id_len + sz_len]);
    Some((
        id,
        if unknown_size { None } else { Some(size) },
        (id_len + sz_len) as u64,
    ))
}

fn read_bounded(file: &mut File, start: u64, end: u64, max_bytes: usize) -> Option<Vec<u8>> {
    let len = end.checked_sub(start)?;
    if len == 0 || len as usize > max_bytes {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn decode_vint(bytes: &[u8], mask_marker: bool) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || bytes.len() < len {
        return None;
    }
    let mut val = if mask_marker {
        (first & (0xFFu8 >> len)) as u64
    } else {
        first as u64
    };
    for &b in &bytes[1..len] {
        val = (val << 8) | b as u64;
    }
    Some((val, len))
}

fn is_unknown_vint(slice: &[u8]) -> bool {
    let Some((&first, rest)) = slice.split_first() else {
        return false;
    };
    let len = first.leading_zeros() as usize + 1;
    let first_mask = 0xFFu8 >> len;
    (first & first_mask) == first_mask && rest.iter().all(|&b| b == 0xFF)
}

fn iter_elements(mut data: &[u8]) -> Vec<(u64, &[u8])> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let Some((id, id_len)) = decode_vint(data, false) else {
            break;
        };
        let rest = &data[id_len..];
        let Some((size, sz_len)) = decode_vint(rest, true) else {
            break;
        };
        let unknown = is_unknown_vint(&rest[..sz_len]);
        let body = &rest[sz_len..];
        if unknown {
            out.push((id, body));
            break;
        }
        let sz = size as usize;
        if sz > body.len() {
            break;
        }
        out.push((id, &body[..sz]));
        data = &body[sz..];
    }
    out
}

fn decode_uint(bytes: &[u8]) -> u64 {
    let mut val = 0u64;
    for &b in bytes.iter().take(8) {
        val = (val << 8) | b as u64;
    }
    val
}

fn parse_info_timestamp_scale(buf: &[u8]) -> Option<u64> {
    for (id, body) in iter_elements(buf) {
        if id == ID_TIMESTAMP_SCALE {
            let scale = decode_uint(body);
            if scale > 0 {
                return Some(scale);
            }
        }
    }
    None
}

fn parse_tracks(
    buf: &[u8],
    wanted_langs: &BTreeSet<String>,
    existing_langs: &BTreeSet<String>,
) -> BTreeMap<u64, SubtitleTrack> {
    let mut selected = BTreeMap::new();
    for (id, entry) in iter_elements(buf) {
        if id != ID_TRACK_ENTRY {
            continue;
        }
        let mut track_num = None;
        let mut track_type = None;
        let mut codec_id = String::new();
        let mut codec_private = Vec::new();
        let mut track_name = String::new();
        let mut lang_iso2 = None;
        let mut lang_ietf = None;
        let mut flag_forced = false;
        let mut flag_hi = false;
        let mut has_encoding = false;

        for (fid, fbody) in iter_elements(entry) {
            match fid {
                ID_TRACK_NUMBER => track_num = Some(decode_uint(fbody)),
                ID_TRACK_TYPE => track_type = Some(decode_uint(fbody)),
                ID_CODEC_ID => {
                    codec_id = String::from_utf8_lossy(fbody).trim_end_matches('\0').to_owned()
                }
                ID_CODEC_PRIVATE => codec_private = fbody.to_vec(),
                ID_TRACK_NAME => {
                    track_name = String::from_utf8_lossy(fbody).trim_end_matches('\0').to_owned()
                }
                ID_LANGUAGE => {
                    let s = String::from_utf8_lossy(fbody).trim_end_matches('\0').to_owned();
                    if !s.is_empty() {
                        lang_iso2 = Some(s);
                    }
                }
                ID_LANGUAGE_IETF => {
                    let s = String::from_utf8_lossy(fbody).trim_end_matches('\0').to_owned();
                    if !s.is_empty() {
                        lang_ietf = Some(s);
                    }
                }
                ID_FLAG_FORCED => flag_forced = decode_uint(fbody) != 0,
                ID_FLAG_HI => flag_hi = decode_uint(fbody) != 0,
                ID_CONTENT_ENCODINGS => has_encoding = true,
                _ => {}
            }
        }

        if track_type != Some(0x11) || has_encoding {
            continue;
        }
        let Some(number) = track_num else {
            continue;
        };
        let extension = match codec_id.as_str() {
            "S_TEXT/UTF8" => "srt",
            "S_TEXT/ASS" => "ass",
            "S_TEXT/SSA" => "ssa",
            "S_TEXT/WEBVTT" => "vtt",
            _ => continue,
        };
        let language = lang_ietf
            .as_deref()
            .and_then(normalize_language_tag)
            .or_else(|| lang_iso2.as_deref().and_then(normalize_language_tag));

        if let Some(lang) = &language {
            if !wanted_langs.is_empty() && !wanted_langs.contains(lang) {
                continue;
            }
            if existing_langs.contains(lang) {
                continue;
            }
        } else if !wanted_langs.is_empty() {
            continue;
        }

        let mut qualifiers = Vec::new();
        if flag_forced {
            qualifiers.push("forced".to_owned());
        }
        let name_upper = track_name.to_ascii_uppercase();
        if flag_hi
            || name_upper.contains("SDH")
            || name_upper.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| t == "HI")
        {
            qualifiers.push("hi".to_owned());
        }

        selected.insert(
            number,
            SubtitleTrack {
                extension: extension.to_owned(),
                language,
                qualifiers,
                codec_private,
                cues: Vec::new(),
            },
        );
    }
    selected
}

fn parse_cluster(
    file: &mut File,
    start: u64,
    end: u64,
    timestamp_scale_ns: u64,
    tracks: &mut BTreeMap<u64, SubtitleTrack>,
) {
    let mut cluster_ts = 0u64;
    let mut pos = start;
    while pos < end {
        let Some((id, size_opt, header_len)) = read_element_header(file, pos, end) else {
            break;
        };
        let data_start = pos + header_len;
        let data_end = match size_opt {
            Some(sz) => data_start.saturating_add(sz).min(end),
            None => end,
        };
        if data_end < data_start {
            break;
        }
        match id {
            ID_CLUSTER_TIMESTAMP => {
                if let Some(buf) = read_bounded(file, data_start, data_end, 16) {
                    cluster_ts = decode_uint(&buf);
                }
            }
            ID_SIMPLE_BLOCK => {
                if let Some(buf) = read_bounded(file, data_start, data_end, 256 * 1024) {
                    push_block_cue(&buf, None, cluster_ts, timestamp_scale_ns, tracks);
                }
            }
            ID_BLOCK_GROUP => {
                if let Some(buf) = read_bounded(file, data_start, data_end, 256 * 1024) {
                    let mut block_bytes = None;
                    let mut duration_units = None;
                    for (gid, gbody) in iter_elements(&buf) {
                        match gid {
                            ID_BLOCK => block_bytes = Some(gbody),
                            ID_BLOCK_DURATION => duration_units = Some(decode_uint(gbody)),
                            _ => {}
                        }
                    }
                    if let Some(block) = block_bytes {
                        push_block_cue(
                            block,
                            duration_units,
                            cluster_ts,
                            timestamp_scale_ns,
                            tracks,
                        );
                    }
                }
            }
            _ => {}
        }
        if size_opt.is_none() {
            break;
        }
        pos = data_end;
    }
}

fn push_block_cue(
    block: &[u8],
    duration_units: Option<u64>,
    cluster_ts: u64,
    timestamp_scale_ns: u64,
    tracks: &mut BTreeMap<u64, SubtitleTrack>,
) {
    let Some((track_num, vlen)) = decode_vint(block, true) else {
        return;
    };
    let Some(track) = tracks.get_mut(&track_num) else {
        return;
    };
    if block.len() < vlen + 3 {
        return;
    }
    let rel_ts = i16::from_be_bytes([block[vlen], block[vlen + 1]]) as i64;
    let payload = &block[vlen + 3..];
    if payload.is_empty() {
        return;
    }
    let abs_units = (cluster_ts as i64 + rel_ts).max(0) as u64;
    let start_ns = abs_units.saturating_mul(timestamp_scale_ns);
    let dur_ns = duration_units
        .map(|d| d.saturating_mul(timestamp_scale_ns))
        .unwrap_or(DEFAULT_DURATION_NS);
    track.cues.push(SubtitleCue {
        start_ns,
        end_ns: start_ns.saturating_add(dur_ns),
        payload: payload.to_vec(),
    });
}

fn render_track(track: &SubtitleTrack) -> Vec<u8> {
    let mut cues = track.cues.clone();
    cues.sort_by_key(|c| (c.start_ns, c.end_ns));

    match track.extension.as_str() {
        "srt" => {
            let mut out = String::new();
            for (i, cue) in cues.iter().enumerate() {
                let text = String::from_utf8_lossy(&cue.payload)
                    .trim_matches('\0')
                    .trim()
                    .to_owned();
                if text.is_empty() {
                    continue;
                }
                out.push_str(&format!(
                    "{}\n{} --> {}\n{}\n\n",
                    i + 1,
                    format_ts_srt(cue.start_ns),
                    format_ts_srt(cue.end_ns),
                    text
                ));
            }
            out.into_bytes()
        }
        "vtt" => {
            let mut out = String::from("WEBVTT\n\n");
            for cue in &cues {
                let text = String::from_utf8_lossy(&cue.payload)
                    .trim_matches('\0')
                    .trim()
                    .to_owned();
                if text.is_empty() {
                    continue;
                }
                out.push_str(&format!(
                    "{} --> {}\n{}\n\n",
                    format_ts_vtt(cue.start_ns),
                    format_ts_vtt(cue.end_ns),
                    text
                ));
            }
            out.into_bytes()
        }
        "ass" | "ssa" => {
            let mut out = if !track.codec_private.is_empty() {
                let mut hdr = String::from_utf8_lossy(&track.codec_private).into_owned();
                if !hdr.ends_with('\n') {
                    hdr.push('\n');
                }
                if !hdr.contains("[Events]") {
                    hdr.push_str("\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
                }
                hdr
            } else {
                "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n".to_owned()
            };
            for cue in &cues {
                let raw = String::from_utf8_lossy(&cue.payload)
                    .trim_matches('\0')
                    .trim()
                    .to_owned();
                if raw.is_empty() {
                    continue;
                }
                // MKV stores ASS dialogue as: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text
                let parts: Vec<&str> = raw.splitn(9, ',').collect();
                let start = format_ts_ass(cue.start_ns);
                let end = format_ts_ass(cue.end_ns);
                if parts.len() == 9 {
                    out.push_str(&format!(
                        "Dialogue: {},{},{},{},{},{},{},{},{},{}\n",
                        parts[1], start, end, parts[2], parts[3], parts[4], parts[5], parts[6], parts[7], parts[8]
                    ));
                } else {
                    out.push_str(&format!(
                        "Dialogue: 0,{start},{end},Default,,0,0,0,,{raw}\n"
                    ));
                }
            }
            out.into_bytes()
        }
        _ => Vec::new(),
    }
}

fn format_ts_srt(ns: u64) -> String {
    let total_ms = ns / 1_000_000;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn format_ts_vtt(ns: u64) -> String {
    let total_ms = ns / 1_000_000;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn format_ts_ass(ns: u64) -> String {
    let total_cs = ns / 10_000_000;
    let cs = total_cs % 100;
    let total_s = total_cs / 100;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

pub fn normalize_language_tag(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "und" {
        return None;
    }
    let mapped = match lower.as_str() {
        "eng" => "en",
        "spa" => "es",
        "fra" | "fre" => "fr",
        "deu" | "ger" => "de",
        "ita" => "it",
        "por" => "pt",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "rus" => "ru",
        "jpn" => "ja",
        "kor" => "ko",
        "zho" | "chi" => "zh",
        "heb" => "he",
        "ara" => "ar",
        "hun" => "hu",
        "ces" | "cze" => "cs",
        "ron" | "rum" => "ro",
        "ell" | "gre" => "el",
        "srp" => "sr",
        "hrv" => "hr",
        "bul" => "bg",
        "tur" => "tr",
        "swe" => "sv",
        "nor" => "no",
        "dan" => "da",
        "fin" => "fi",
        "ukr" => "uk",
        other => other,
    };
    if (2..=12).contains(&mapped.len())
        && mapped
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !mapped.starts_with('-')
        && !mapped.ends_with('-')
    {
        Some(mapped.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn encode_id(id: u64) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        bytes[start..].to_vec()
    }

    fn encode_size(size: usize) -> Vec<u8> {
        let n = size as u64;
        if n < 0x7F {
            vec![0x80 | n as u8]
        } else if n < 0x3FFF {
            vec![0x40 | ((n >> 8) as u8), (n & 0xFF) as u8]
        } else {
            vec![
                0x20 | ((n >> 16) as u8),
                ((n >> 8) & 0xFF) as u8,
                (n & 0xFF) as u8,
            ]
        }
    }

    fn ebml_elem(id: u64, body: &[u8]) -> Vec<u8> {
        let mut out = encode_id(id);
        out.extend(encode_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn build_sample_mkv() -> Vec<u8> {
        let ebml_header = ebml_elem(0x1A45_DFA3, &ebml_elem(0x4282, b"matroska"));

        let info = ebml_elem(ID_INFO, &ebml_elem(ID_TIMESTAMP_SCALE, &1_000_000u32.to_be_bytes()));

        // Track 1: English SRT, forced
        let mut t1 = Vec::new();
        t1.extend(ebml_elem(ID_TRACK_NUMBER, &[1]));
        t1.extend(ebml_elem(ID_TRACK_TYPE, &[0x11]));
        t1.extend(ebml_elem(ID_CODEC_ID, b"S_TEXT/UTF8"));
        t1.extend(ebml_elem(ID_LANGUAGE, b"eng"));
        t1.extend(ebml_elem(ID_FLAG_FORCED, &[1]));

        // Track 2: Japanese ASS, HI
        let mut t2 = Vec::new();
        t2.extend(ebml_elem(ID_TRACK_NUMBER, &[2]));
        t2.extend(ebml_elem(ID_TRACK_TYPE, &[0x11]));
        t2.extend(ebml_elem(ID_CODEC_ID, b"S_TEXT/ASS"));
        t2.extend(ebml_elem(ID_LANGUAGE_IETF, b"ja"));
        t2.extend(ebml_elem(ID_FLAG_HI, &[1]));
        t2.extend(ebml_elem(
            ID_CODEC_PRIVATE,
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        ));

        // Track 3: Bitmap PGS (must be skipped)
        let mut t3 = Vec::new();
        t3.extend(ebml_elem(ID_TRACK_NUMBER, &[3]));
        t3.extend(ebml_elem(ID_TRACK_TYPE, &[0x11]));
        t3.extend(ebml_elem(ID_CODEC_ID, b"S_HDMV/PGS"));
        t3.extend(ebml_elem(ID_LANGUAGE, b"fra"));

        let mut tracks_body = Vec::new();
        tracks_body.extend(ebml_elem(ID_TRACK_ENTRY, &t1));
        tracks_body.extend(ebml_elem(ID_TRACK_ENTRY, &t2));
        tracks_body.extend(ebml_elem(ID_TRACK_ENTRY, &t3));
        let tracks = ebml_elem(ID_TRACKS, &tracks_body);

        // Cluster at 1000 ms
        let mut blk1 = vec![0x81, 0x00, 0x00, 0x00]; // track 1, rel 0, flags 0
        blk1.extend_from_slice(b"Hello world");
        let mut bg1 = ebml_elem(ID_BLOCK, &blk1);
        bg1.extend(ebml_elem(ID_BLOCK_DURATION, &2_500u16.to_be_bytes()));

        let mut blk2 = vec![0x82, 0x01, 0xF4, 0x00]; // track 2, rel +500 ms, flags 0
        blk2.extend_from_slice(b"0,0,Default,,0,0,0,,Konbanwa");
        let mut bg2 = ebml_elem(ID_BLOCK, &blk2);
        bg2.extend(ebml_elem(ID_BLOCK_DURATION, &1_500u16.to_be_bytes()));

        let mut cluster_body = Vec::new();
        cluster_body.extend(ebml_elem(ID_CLUSTER_TIMESTAMP, &1_000u16.to_be_bytes()));
        cluster_body.extend(ebml_elem(ID_BLOCK_GROUP, &bg1));
        cluster_body.extend(ebml_elem(ID_BLOCK_GROUP, &bg2));
        let cluster = ebml_elem(ID_CLUSTER, &cluster_body);

        let mut seg_body = Vec::new();
        seg_body.extend(info);
        seg_body.extend(tracks);
        seg_body.extend(cluster);
        let segment = ebml_elem(ID_SEGMENT, &seg_body);

        let mut file = ebml_header;
        file.extend(segment);
        file
    }

    #[test]
    fn extracts_srt_and_ass_tracks_with_flags_and_filtering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.mkv");
        fs::write(&path, build_sample_mkv())?;

        let all = extract_embedded_subtitles(&path, &[], &[])?;
        assert_eq!(all.len(), 2);

        let en = all.iter().find(|f| f.language.as_deref() == Some("en")).unwrap();
        assert_eq!(en.extension, "srt");
        assert_eq!(en.qualifiers, vec!["forced"]);
        let en_text = String::from_utf8(en.content.clone())?;
        assert!(en_text.contains("00:00:01,000 --> 00:00:03,500"));
        assert!(en_text.contains("Hello world"));

        let ja = all.iter().find(|f| f.language.as_deref() == Some("ja")).unwrap();
        assert_eq!(ja.extension, "ass");
        assert_eq!(ja.qualifiers, vec!["hi"]);
        let ja_text = String::from_utf8(ja.content.clone())?;
        assert!(ja_text.contains("Dialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,Konbanwa"));

        // Language filter keeps only requested language.
        let filtered = extract_embedded_subtitles(&path, &["ja".into()], &[])?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].language.as_deref(), Some("ja"));

        // Existing sidecar skips that language.
        let existing = vec![ExistingSidecar {
            kind: AssetKind::Subtitle,
            language: Some("en".into()),
            extension: "srt".into(),
            qualifiers: vec![],
        }];
        let remaining = extract_embedded_subtitles(&path, &[], &existing)?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].language.as_deref(), Some("ja"));
        Ok(())
    }

    #[test]
    fn non_mkv_returns_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dummy.mkv");
        fs::write(&path, vec![1u8; 70_000])?;
        assert!(extract_embedded_subtitles(&path, &[], &[])?.is_empty());
        Ok(())
    }
}
