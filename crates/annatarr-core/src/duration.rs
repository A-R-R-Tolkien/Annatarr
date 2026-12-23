//! Pure-Rust video container duration probing for MP4/MOV/M4V/3GP, MKV/WebM, and AVI.
//!
//! Reads only container headers (seeking past media payloads) and enforces strict
//! element-count and metadata-size bounds. Returns `None` for unparseable, truncated,
//! unsupported, or non-video files so callers never treat missing metadata as a signal.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

const MAX_ELEMENTS: usize = 4096;
const MAX_META_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DURATION_SECS: i64 = 86_400 * 30;
const DEFAULT_EBML_TIMESTAMP_SCALE: u64 = 1_000_000;

/// Probes the duration of a local video file in whole seconds.
///
/// Returns `Some(seconds)` only when the container parses cleanly, declares at least
/// one video track, and yields a positive duration within sanity bounds.
pub fn probe_video_duration(path: &Path) -> Option<i64> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 8 {
        return None;
    }

    let mut prefix = [0u8; 12];
    let prefix_len = read_prefix(&mut file, &mut prefix)?;
    let head = &prefix[..prefix_len];

    if head.len() >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        file.seek(SeekFrom::Start(0)).ok()?;
        parse_matroska(&mut file, file_len)
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
        file.seek(SeekFrom::Start(12)).ok()?;
        parse_avi(&mut file, file_len)
    } else if head.len() >= 8
        && matches!(
            &head[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"junk" | b"pnot"
        )
    {
        file.seek(SeekFrom::Start(0)).ok()?;
        parse_isobmff(&mut file, file_len)
    } else {
        None
    }
}

fn read_prefix<R: Read>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(total)
}

fn sanitize_seconds(secs: f64) -> Option<i64> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    let rounded = secs.round();
    if !rounded.is_finite() || rounded < 1.0 || rounded >= MAX_DURATION_SECS as f64 {
        return None;
    }
    Some(rounded as i64)
}

fn read_exact_bounded<R: Read>(reader: &mut R, len: u64) -> Option<Vec<u8>> {
    if len > MAX_META_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).ok()?;
    Some(buf)
}

// ---------------------------------------------------------------------------
// ISOBMFF (MP4 / MOV / M4V / 3GP / 3G2 / MJ2)
// ---------------------------------------------------------------------------

fn parse_isobmff<R: Read + Seek>(reader: &mut R, file_len: u64) -> Option<i64> {
    let mut pos: u64 = 0;
    let mut header = [0u8; 8];

    for _ in 0..MAX_ELEMENTS {
        if pos >= file_len {
            break;
        }
        if file_len - pos < 8 {
            return None;
        }
        reader.seek(SeekFrom::Start(pos)).ok()?;
        reader.read_exact(&mut header).ok()?;

        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let box_type: [u8; 4] = [header[4], header[5], header[6], header[7]];

        let (payload_start, box_end) = match size32 {
            0 => (pos.checked_add(8)?, file_len),
            1 => {
                if file_len - pos < 16 {
                    return None;
                }
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext).ok()?;
                let large = u64::from_be_bytes(ext);
                if large < 16 {
                    return None;
                }
                (pos.checked_add(16)?, pos.checked_add(large)?)
            }
            n if n < 8 => return None,
            n => (pos.checked_add(8)?, pos.checked_add(n as u64)?),
        };

        if box_end > file_len || box_end < payload_start {
            return None;
        }

        if &box_type == b"moov" {
            let payload_len = box_end - payload_start;
            let data = read_exact_bounded(reader, payload_len)?;
            return parse_moov(&data);
        }

        pos = box_end;
    }

    None
}

fn parse_moov(data: &[u8]) -> Option<i64> {
    let mut mvhd_secs: Option<i64> = None;
    let mut has_video = false;
    let mut video_mdhd_secs: Option<i64> = None;
    let mut budget = MAX_ELEMENTS;

    for_each_iso_box(data, &mut budget, |box_type, payload, budget| match box_type {
        b"mvhd" => {
            if mvhd_secs.is_none() {
                mvhd_secs = parse_iso_header_duration(payload);
            }
        }
        b"trak" => {
            let (is_video, mdhd_secs) = parse_trak(payload, budget);
            if is_video {
                has_video = true;
                if let Some(secs) = mdhd_secs {
                    video_mdhd_secs = Some(video_mdhd_secs.map_or(secs, |cur| cur.max(secs)));
                }
            }
        }
        _ => {}
    })?;

    if !has_video {
        return None;
    }
    mvhd_secs.or(video_mdhd_secs)
}

fn parse_trak(data: &[u8], budget: &mut usize) -> (bool, Option<i64>) {
    let mut is_video = false;
    let mut mdhd_secs: Option<i64> = None;

    let _ = for_each_iso_box(data, budget, |box_type, payload, budget| {
        if box_type == b"mdia" {
            let mut inner_video = false;
            let mut inner_secs: Option<i64> = None;
            let _ = for_each_iso_box(payload, budget, |inner_type, inner_payload, _| {
                match inner_type {
                    b"hdlr" => {
                        // FullBox: version(1) + flags(3) + pre_defined(4) + handler_type(4)
                        if inner_payload.len() >= 12 && &inner_payload[8..12] == b"vide" {
                            inner_video = true;
                        }
                    }
                    b"mdhd" => {
                        inner_secs = parse_iso_header_duration(inner_payload);
                    }
                    _ => {}
                }
            });
            if inner_video {
                is_video = true;
                if let Some(secs) = inner_secs {
                    mdhd_secs = Some(mdhd_secs.map_or(secs, |cur| cur.max(secs)));
                }
            }
        }
    });

    (is_video, mdhd_secs)
}

fn parse_iso_header_duration(payload: &[u8]) -> Option<i64> {
    let version = *payload.first()?;
    let (timescale, duration) = match version {
        0 => {
            // version(1) + flags(3) + ctime(4) + mtime(4) + timescale(4) + duration(4)
            if payload.len() < 20 {
                return None;
            }
            let ts = u32::from_be_bytes(payload[12..16].try_into().ok()?);
            let dur = u32::from_be_bytes(payload[16..20].try_into().ok()?) as u64;
            (ts, dur)
        }
        1 => {
            // version(1) + flags(3) + ctime(8) + mtime(8) + timescale(4) + duration(8)
            if payload.len() < 32 {
                return None;
            }
            let ts = u32::from_be_bytes(payload[20..24].try_into().ok()?);
            let dur = u64::from_be_bytes(payload[24..32].try_into().ok()?);
            (ts, dur)
        }
        _ => return None,
    };

    if timescale == 0 || duration == 0 {
        return None;
    }
    sanitize_seconds(duration as f64 / timescale as f64)
}

fn for_each_iso_box<F>(data: &[u8], budget: &mut usize, mut f: F) -> Option<()>
where
    F: FnMut(&[u8; 4], &[u8], &mut usize),
{
    let mut offset = 0usize;
    while offset < data.len() {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;

        if data.len() - offset < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?);
        let box_type: [u8; 4] = data[offset + 4..offset + 8].try_into().ok()?;

        let (payload_start, box_end) = match size32 {
            0 => (offset.checked_add(8)?, data.len()),
            1 => {
                if data.len() - offset < 16 {
                    return None;
                }
                let large = u64::from_be_bytes(data[offset + 8..offset + 16].try_into().ok()?);
                if large < 16 {
                    return None;
                }
                let large_usize = usize::try_from(large).ok()?;
                (offset.checked_add(16)?, offset.checked_add(large_usize)?)
            }
            n if n < 8 => return None,
            n => (offset.checked_add(8)?, offset.checked_add(n as usize)?),
        };

        if box_end > data.len() || box_end < payload_start {
            return None;
        }
        f(&box_type, &data[payload_start..box_end], budget);
        offset = box_end;
    }
    Some(())
}

// ---------------------------------------------------------------------------
// Matroska / WebM (EBML)
// ---------------------------------------------------------------------------

const EBML_HEADER_ID: u32 = 0x1A45_DFA3;
const MKV_SEGMENT_ID: u32 = 0x1853_8067;
const MKV_SEEK_HEAD_ID: u32 = 0x114D_9B74;
const MKV_SEEK_ID: u32 = 0x4DBB;
const MKV_SEEK_TARGET_ID: u32 = 0x53AB;
const MKV_SEEK_POSITION_ID: u32 = 0x53AC;
const MKV_INFO_ID: u32 = 0x1549_A966;
const MKV_TIMESTAMP_SCALE_ID: u32 = 0x2A_D7B1;
const MKV_DURATION_ID: u32 = 0x4489;
const MKV_TRACKS_ID: u32 = 0x1654_AE6B;
const MKV_TRACK_ENTRY_ID: u32 = 0xAE;
const MKV_TRACK_TYPE_ID: u32 = 0x83;
const MKV_CLUSTER_ID: u32 = 0x1F43_B675;

fn read_vint_id<R: Read>(reader: &mut R) -> Option<(u32, u64)> {
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).ok()?;
    let b0 = first[0];
    if b0 == 0 {
        return None;
    }
    let len = b0.leading_zeros() as usize + 1;
    if len > 4 {
        return None;
    }
    let mut id = b0 as u32;
    if len > 1 {
        let mut rest = [0u8; 3];
        reader.read_exact(&mut rest[..len - 1]).ok()?;
        for &b in &rest[..len - 1] {
            id = (id << 8) | b as u32;
        }
    }
    Some((id, len as u64))
}

fn read_vint_size<R: Read>(reader: &mut R) -> Option<(Option<u64>, u64)> {
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).ok()?;
    let b0 = first[0];
    if b0 == 0 {
        return None;
    }
    let len = b0.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    // An eight-byte size uses the entire first byte for the length marker.
    let mask = 0xFFu64 >> len;
    let mut value = u64::from(b0) & mask;
    let mut all_ones = mask;
    if len > 1 {
        let mut rest = [0u8; 7];
        reader.read_exact(&mut rest[..len - 1]).ok()?;
        for &b in &rest[..len - 1] {
            value = (value << 8) | b as u64;
            all_ones = (all_ones << 8) | 0xFF;
        }
    }
    let size = if value == all_ones { None } else { Some(value) };
    Some((size, len as u64))
}

fn read_ebml_uint(data: &[u8]) -> Option<u64> {
    if data.is_empty() || data.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in data {
        val = (val << 8) | b as u64;
    }
    Some(val)
}

fn parse_matroska<R: Read + Seek>(reader: &mut R, file_len: u64) -> Option<i64> {
    let mut pos: u64 = 0;

    // First element must be EBML header with a known size.
    let (id, id_len) = read_vint_id(reader)?;
    if id != EBML_HEADER_ID {
        return None;
    }
    let (header_size, size_len) = read_vint_size(reader)?;
    let header_size = header_size?;
    pos = pos
        .checked_add(id_len)?
        .checked_add(size_len)?
        .checked_add(header_size)?;
    if pos > file_len {
        return None;
    }

    // Locate the top-level Segment element.
    let mut segment_data_start = None;
    let mut segment_end = file_len;
    for _ in 0..MAX_ELEMENTS {
        if pos >= file_len {
            break;
        }
        reader.seek(SeekFrom::Start(pos)).ok()?;
        let (elem_id, el_id_len) = read_vint_id(reader)?;
        let (elem_size, el_size_len) = read_vint_size(reader)?;
        let data_start = pos.checked_add(el_id_len)?.checked_add(el_size_len)?;
        if data_start > file_len {
            return None;
        }
        if elem_id == MKV_SEGMENT_ID {
            segment_data_start = Some(data_start);
            segment_end = match elem_size {
                Some(s) => data_start.checked_add(s)?.min(file_len),
                None => file_len,
            };
            break;
        }
        let s = elem_size?;
        pos = data_start.checked_add(s)?;
        if pos > file_len {
            return None;
        }
    }

    let segment_data_start = segment_data_start?;
    let mut pos = segment_data_start;
    let mut info_secs: Option<i64> = None;
    let mut seen_info = false;
    let mut has_video = false;
    let mut seen_tracks = false;
    let mut seek_info: Option<u64> = None;
    let mut seek_tracks: Option<u64> = None;

    for _ in 0..MAX_ELEMENTS {
        if pos >= segment_end || (seen_info && seen_tracks) {
            break;
        }
        reader.seek(SeekFrom::Start(pos)).ok()?;
        let (elem_id, el_id_len) = read_vint_id(reader)?;
        let (elem_size, el_size_len) = read_vint_size(reader)?;
        let data_start = pos.checked_add(el_id_len)?.checked_add(el_size_len)?;
        if data_start > segment_end {
            break;
        }

        match elem_id {
            MKV_SEEK_HEAD_ID => {
                if let Some(s) = elem_size {
                    if s <= MAX_META_BYTES && data_start.checked_add(s)? <= segment_end {
                        if let Some(buf) = read_exact_bounded(reader, s) {
                            parse_mkv_seek_head(&buf, &mut seek_info, &mut seek_tracks);
                        }
                    }
                    pos = data_start.checked_add(s)?;
                } else {
                    break;
                }
            }
            MKV_INFO_ID => {
                let s = elem_size?;
                if data_start.checked_add(s)? > segment_end {
                    return None;
                }
                if let Some(buf) = read_exact_bounded(reader, s) {
                    info_secs = parse_mkv_info(&buf);
                    seen_info = true;
                }
                pos = data_start.checked_add(s)?;
            }
            MKV_TRACKS_ID => {
                let s = elem_size?;
                if data_start.checked_add(s)? > segment_end {
                    return None;
                }
                if let Some(buf) = read_exact_bounded(reader, s) {
                    has_video = parse_mkv_tracks(&buf);
                    seen_tracks = true;
                }
                pos = data_start.checked_add(s)?;
            }
            MKV_CLUSTER_ID => break,
            _ => {
                let Some(s) = elem_size else {
                    break;
                };
                pos = data_start.checked_add(s)?;
            }
        }
    }

    // If Info or Tracks sit behind Clusters, follow SeekHead offsets directly.
    if !seen_info {
        if let Some(rel) = seek_info {
            if let Some(buf) = read_seeked_mkv_element(
                reader,
                segment_data_start,
                segment_end,
                rel,
                MKV_INFO_ID,
            ) {
                info_secs = parse_mkv_info(&buf);
                seen_info = true;
            }
        }
    }

    if !seen_tracks {
        if let Some(rel) = seek_tracks {
            if let Some(buf) = read_seeked_mkv_element(
                reader,
                segment_data_start,
                segment_end,
                rel,
                MKV_TRACKS_ID,
            ) {
                has_video = parse_mkv_tracks(&buf);
                seen_tracks = true;
            }
        }
    }

    if seen_info && seen_tracks && has_video {
        info_secs
    } else {
        None
    }
}

fn read_seeked_mkv_element<R: Read + Seek>(
    reader: &mut R,
    segment_data_start: u64,
    segment_end: u64,
    rel_pos: u64,
    expected_id: u32,
) -> Option<Vec<u8>> {
    let target = segment_data_start.checked_add(rel_pos)?;
    if target >= segment_end {
        return None;
    }
    reader.seek(SeekFrom::Start(target)).ok()?;
    let (id, id_len) = read_vint_id(reader)?;
    if id != expected_id {
        return None;
    }
    let (size, size_len) = read_vint_size(reader)?;
    let size = size?;
    let data_start = target.checked_add(id_len)?.checked_add(size_len)?;
    if data_start.checked_add(size)? > segment_end {
        return None;
    }
    read_exact_bounded(reader, size)
}

fn parse_mkv_seek_head(data: &[u8], seek_info: &mut Option<u64>, seek_tracks: &mut Option<u64>) {
    let mut cursor = Cursor::new(data);
    let end = data.len() as u64;
    for _ in 0..MAX_ELEMENTS {
        if cursor.position() >= end {
            break;
        }
        let Some((id, _)) = read_vint_id(&mut cursor) else {
            break;
        };
        let Some((Some(size), _)) = read_vint_size(&mut cursor) else {
            break;
        };
        let start = cursor.position();
        let Some(next) = start.checked_add(size) else {
            break;
        };
        if next > end {
            break;
        }
        if id == MKV_SEEK_ID {
            let mut target_id = None;
            let mut target_pos = None;
            let mut inner = Cursor::new(&data[start as usize..next as usize]);
            for _ in 0..16 {
                if inner.position() >= size {
                    break;
                }
                let Some((sid, _)) = read_vint_id(&mut inner) else {
                    break;
                };
                let Some((Some(ssize), _)) = read_vint_size(&mut inner) else {
                    break;
                };
                let sstart = inner.position();
                let Some(snext) = sstart.checked_add(ssize) else {
                    break;
                };
                if snext > size {
                    break;
                }
                let slice = &data[(start + sstart) as usize..(start + snext) as usize];
                match sid {
                    MKV_SEEK_TARGET_ID => {
                        target_id = read_ebml_uint(slice).and_then(|v| u32::try_from(v).ok());
                    }
                    MKV_SEEK_POSITION_ID => {
                        target_pos = read_ebml_uint(slice);
                    }
                    _ => {}
                }
                inner.set_position(snext);
            }
            if let (Some(tid), Some(tpos)) = (target_id, target_pos) {
                if tid == MKV_INFO_ID && seek_info.is_none() {
                    *seek_info = Some(tpos);
                } else if tid == MKV_TRACKS_ID && seek_tracks.is_none() {
                    *seek_tracks = Some(tpos);
                }
            }
        }
        cursor.set_position(next);
    }
}

fn parse_mkv_info(data: &[u8]) -> Option<i64> {
    let mut cursor = Cursor::new(data);
    let end = data.len() as u64;
    let mut timestamp_scale = DEFAULT_EBML_TIMESTAMP_SCALE;
    let mut duration: Option<f64> = None;

    for _ in 0..MAX_ELEMENTS {
        if cursor.position() >= end {
            break;
        }
        let (id, _) = read_vint_id(&mut cursor)?;
        let (size, _) = read_vint_size(&mut cursor)?;
        let size = size?;
        let start = cursor.position();
        let next = start.checked_add(size)?;
        if next > end {
            return None;
        }
        let slice = &data[start as usize..next as usize];
        match id {
            MKV_TIMESTAMP_SCALE_ID => {
                if let Some(scale) = read_ebml_uint(slice) {
                    if scale > 0 {
                        timestamp_scale = scale;
                    }
                }
            }
            MKV_DURATION_ID => match slice.len() {
                4 => {
                    let bytes: [u8; 4] = slice.try_into().ok()?;
                    duration = Some(f32::from_be_bytes(bytes) as f64);
                }
                8 => {
                    let bytes: [u8; 8] = slice.try_into().ok()?;
                    duration = Some(f64::from_be_bytes(bytes));
                }
                _ => return None,
            },
            _ => {}
        }
        cursor.set_position(next);
    }

    let dur = duration?;
    sanitize_seconds((dur * timestamp_scale as f64) / 1_000_000_000.0)
}

fn parse_mkv_tracks(data: &[u8]) -> bool {
    let mut cursor = Cursor::new(data);
    let end = data.len() as u64;

    for _ in 0..MAX_ELEMENTS {
        if cursor.position() >= end {
            break;
        }
        let Some((id, _)) = read_vint_id(&mut cursor) else {
            break;
        };
        let Some((Some(size), _)) = read_vint_size(&mut cursor) else {
            break;
        };
        let start = cursor.position();
        let Some(next) = start.checked_add(size) else {
            break;
        };
        if next > end {
            break;
        }
        if id == MKV_TRACK_ENTRY_ID {
            let mut inner = Cursor::new(&data[start as usize..next as usize]);
            for _ in 0..MAX_ELEMENTS {
                if inner.position() >= size {
                    break;
                }
                let Some((tid, _)) = read_vint_id(&mut inner) else {
                    break;
                };
                let Some((Some(tsize), _)) = read_vint_size(&mut inner) else {
                    break;
                };
                let tstart = inner.position();
                let Some(tnext) = tstart.checked_add(tsize) else {
                    break;
                };
                if tnext > size {
                    break;
                }
                if tid == MKV_TRACK_TYPE_ID {
                    let slice = &data[(start + tstart) as usize..(start + tnext) as usize];
                    if read_ebml_uint(slice) == Some(1) {
                        return true;
                    }
                }
                inner.set_position(tnext);
            }
        }
        cursor.set_position(next);
    }

    false
}

// ---------------------------------------------------------------------------
// AVI (RIFF)
// ---------------------------------------------------------------------------

fn parse_avi<R: Read + Seek>(reader: &mut R, file_len: u64) -> Option<i64> {
    let mut pos: u64 = 12;
    let mut header = [0u8; 8];

    for _ in 0..MAX_ELEMENTS {
        if pos >= file_len || file_len - pos < 8 {
            break;
        }
        reader.seek(SeekFrom::Start(pos)).ok()?;
        reader.read_exact(&mut header).ok()?;

        let fourcc: [u8; 4] = [header[0], header[1], header[2], header[3]];
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
        let payload_start = pos.checked_add(8)?;
        let payload_end = payload_start.checked_add(size)?;
        if payload_end > file_len {
            return None;
        }

        if &fourcc == b"LIST" && size >= 4 {
            let mut list_type = [0u8; 4];
            reader.read_exact(&mut list_type).ok()?;
            if &list_type == b"hdrl" {
                let data = read_exact_bounded(reader, size - 4)?;
                return parse_avi_hdrl(&data);
            }
        }

        let padded = size.checked_add(size & 1)?;
        pos = payload_start.checked_add(padded)?;
    }

    None
}

fn parse_avi_hdrl(data: &[u8]) -> Option<i64> {
    let mut avih_secs: Option<i64> = None;
    let mut has_video = false;
    let mut video_strh_secs: Option<i64> = None;
    let mut offset = 0usize;

    for _ in 0..MAX_ELEMENTS {
        if offset >= data.len() || data.len() - offset < 8 {
            break;
        }
        let fourcc = &data[offset..offset + 4];
        let size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let payload_start = offset.checked_add(8)?;
        let payload_end = payload_start.checked_add(size)?;
        if payload_end > data.len() {
            return None;
        }
        let payload = &data[payload_start..payload_end];

        match fourcc {
            b"avih" if payload.len() >= 40 => {
                let us_per_frame = u32::from_le_bytes(payload[0..4].try_into().ok()?);
                let total_frames = u32::from_le_bytes(payload[16..20].try_into().ok()?);
                if us_per_frame > 0 && total_frames > 0 {
                    avih_secs =
                        sanitize_seconds((total_frames as f64 * us_per_frame as f64) / 1_000_000.0);
                }
            }
            b"LIST" if payload.len() >= 4 && &payload[0..4] == b"strl" => {
                let (is_video, secs) = parse_avi_strl(&payload[4..]);
                if is_video {
                    has_video = true;
                    if let Some(s) = secs {
                        video_strh_secs = Some(video_strh_secs.map_or(s, |cur| cur.max(s)));
                    }
                }
            }
            _ => {}
        }

        let padded = size.checked_add(size & 1)?;
        offset = payload_start.checked_add(padded)?;
    }

    if !has_video {
        return None;
    }
    video_strh_secs.or(avih_secs)
}

fn parse_avi_strl(data: &[u8]) -> (bool, Option<i64>) {
    let mut is_video = false;
    let mut secs: Option<i64> = None;
    let mut offset = 0usize;

    for _ in 0..MAX_ELEMENTS {
        if offset >= data.len() || data.len() - offset < 8 {
            break;
        }
        let fourcc = &data[offset..offset + 4];
        let Ok(raw_size) = data[offset + 4..offset + 8].try_into() else {
            break;
        };
        let size = u32::from_le_bytes(raw_size) as usize;
        let Some(payload_start) = offset.checked_add(8) else {
            break;
        };
        let Some(payload_end) = payload_start.checked_add(size) else {
            break;
        };
        if payload_end > data.len() {
            break;
        }
        let payload = &data[payload_start..payload_end];

        if fourcc == b"strh" && payload.len() >= 36 && &payload[0..4] == b"vids" {
            is_video = true;
            if let (Ok(sb), Ok(rb), Ok(lb)) = (
                payload[20..24].try_into(),
                payload[24..28].try_into(),
                payload[32..36].try_into(),
            ) {
                let scale = u32::from_le_bytes(sb);
                let rate = u32::from_le_bytes(rb);
                let length = u32::from_le_bytes(lb);
                if rate > 0 && scale > 0 && length > 0 {
                    secs = sanitize_seconds((length as f64 * scale as f64) / rate as f64);
                }
            }
        }

        let Some(padded) = size.checked_add(size & 1) else {
            break;
        };
        let Some(next) = payload_start.checked_add(padded) else {
            break;
        };
        offset = next;
    }

    (is_video, secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_temp(bytes: &[u8]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 12]; // version/flags + ctime + mtime
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &p)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut p = vec![1u8, 0, 0, 0];
        p.extend_from_slice(&[0u8; 16]); // ctime(8) + mtime(8)
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &p)
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 8];
        p.extend_from_slice(handler);
        iso_box(b"hdlr", &p)
    }

    #[test]
    fn reads_eight_byte_mkv_sizes() {
        let known = [1, 0, 0, 0, 0, 0, 0, 42];
        assert_eq!(read_vint_size(&mut &known[..]), Some((Some(42), 8)));
        let unknown = [1, 255, 255, 255, 255, 255, 255, 255];
        assert_eq!(read_vint_size(&mut &unknown[..]), Some((None, 8)));
        assert_eq!(read_vint_size(&mut &known[..7]), None);
    }

    fn mkv_vint_size(val: u64) -> Vec<u8> {
        if val < 0x7F {
            vec![0x80 | (val as u8)]
        } else if val < 0x3FFF {
            let v = 0x4000u16 | (val as u16);
            v.to_be_bytes().to_vec()
        } else {
            let v = 0x1000_0000u32 | (val as u32);
            v.to_be_bytes().to_vec()
        }
    }

    fn mkv_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&mkv_vint_size(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn riff_chunk(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            out.push(0);
        }
        out
    }

    fn avi_fixture(handler: &[u8; 4]) -> Vec<u8> {
        let mut avih = vec![0u8; 40];
        avih[0..4].copy_from_slice(&41_667u32.to_le_bytes()); // ~24 fps
        avih[16..20].copy_from_slice(&2400u32.to_le_bytes()); // ~100s

        let mut strh = vec![0u8; 36];
        strh[0..4].copy_from_slice(handler);
        strh[20..24].copy_from_slice(&1u32.to_le_bytes()); // scale
        strh[24..28].copy_from_slice(&24u32.to_le_bytes()); // rate
        strh[32..36].copy_from_slice(&14400u32.to_le_bytes()); // 600s

        let mut strl_body = b"strl".to_vec();
        strl_body.extend_from_slice(&riff_chunk(b"strh", &strh));

        let mut hdrl_body = b"hdrl".to_vec();
        hdrl_body.extend_from_slice(&riff_chunk(b"avih", &avih));
        hdrl_body.extend_from_slice(&riff_chunk(b"LIST", &strl_body));

        let hdrl = riff_chunk(b"LIST", &hdrl_body);
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&((4 + hdrl.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"AVI ");
        out.extend_from_slice(&hdrl);
        out
    }

    #[test]
    fn mp4_v0_returns_exact_seconds() {
        let ftyp = iso_box(b"ftyp", b"isom\0\0\x02\0isom");
        let mdia = iso_box(b"mdia", &hdlr(b"vide"));
        let trak = iso_box(b"trak", &mdia);
        let mut moov_body = mvhd_v0(1000, 5_782_000);
        moov_body.extend_from_slice(&trak);
        let mut data = ftyp;
        data.extend_from_slice(&iso_box(b"moov", &moov_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), Some(5782));
    }

    #[test]
    fn mp4_v1_skips_mdat_and_returns_exact_seconds() {
        let ftyp = iso_box(b"ftyp", b"isom\0\0\x02\0isom");
        let mdat = iso_box(b"mdat", &vec![0xAA; 128]);
        let mdia = iso_box(b"mdia", &hdlr(b"vide"));
        let trak = iso_box(b"trak", &mdia);
        let mut moov_body = mvhd_v1(90_000, 90_000 * 7_200);
        moov_body.extend_from_slice(&trak);
        let mut data = ftyp;
        data.extend_from_slice(&mdat);
        data.extend_from_slice(&iso_box(b"moov", &moov_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), Some(7200));
    }

    #[test]
    fn mp4_audio_only_returns_none() {
        let ftyp = iso_box(b"ftyp", b"M4A \0\0\0\0");
        let mdia = iso_box(b"mdia", &hdlr(b"soun"));
        let trak = iso_box(b"trak", &mdia);
        let mut moov_body = mvhd_v0(1000, 240_000);
        moov_body.extend_from_slice(&trak);
        let mut data = ftyp;
        data.extend_from_slice(&iso_box(b"moov", &moov_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), None);
    }

    #[test]
    fn mkv_f64_duration_returns_exact_seconds() {
        let ebml = mkv_elem(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        let mut info_body = mkv_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes());
        info_body.extend_from_slice(&mkv_elem(&[0x44, 0x89], &5_400_000.0f64.to_be_bytes()));
        let info = mkv_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);
        let entry = mkv_elem(&[0xAE], &mkv_elem(&[0x83], &[1]));
        let tracks = mkv_elem(&[0x16, 0x54, 0xAE, 0x6B], &entry);

        let mut seg_body = info;
        seg_body.extend_from_slice(&tracks);
        let mut data = ebml;
        data.extend_from_slice(&mkv_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), Some(5400));
    }

    #[test]
    fn mkv_f32_with_seek_head_past_cluster_returns_exact_seconds() {
        let ebml = mkv_elem(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        let mut info_body = mkv_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes());
        info_body.extend_from_slice(&mkv_elem(&[0x44, 0x89], &6_120_000.0f32.to_be_bytes()));
        let info = mkv_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);
        let entry = mkv_elem(&[0xAE], &mkv_elem(&[0x83], &[1]));
        let tracks = mkv_elem(&[0x16, 0x54, 0xAE, 0x6B], &entry);
        let cluster = mkv_elem(&[0x1F, 0x43, 0xB6, 0x75], &[0u8; 16]);

        // Placeholder SeekHead to compute exact byte lengths first.
        let build_seek_head = |info_pos: u8, tracks_pos: u8| {
            let mut s1 = mkv_elem(&[0x53, 0xAB], &[0x15, 0x49, 0xA9, 0x66]);
            s1.extend_from_slice(&mkv_elem(&[0x53, 0xAC], &[info_pos]));
            let mut s2 = mkv_elem(&[0x53, 0xAB], &[0x16, 0x54, 0xAE, 0x6B]);
            s2.extend_from_slice(&mkv_elem(&[0x53, 0xAC], &[tracks_pos]));
            let mut body = mkv_elem(&[0x4D, 0xBB], &s1);
            body.extend_from_slice(&mkv_elem(&[0x4D, 0xBB], &s2));
            mkv_elem(&[0x11, 0x4D, 0x9B, 0x74], &body)
        };
        let sh_len = build_seek_head(0, 0).len();
        let info_pos = (sh_len + cluster.len()) as u8;
        let tracks_pos = (sh_len + cluster.len() + info.len()) as u8;

        let mut seg_body = build_seek_head(info_pos, tracks_pos);
        seg_body.extend_from_slice(&cluster);
        seg_body.extend_from_slice(&info);
        seg_body.extend_from_slice(&tracks);

        let mut data = ebml;
        data.extend_from_slice(&mkv_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), Some(6120));
    }

    #[test]
    fn mkv_audio_only_returns_none() {
        let ebml = mkv_elem(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        let info = mkv_elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &mkv_elem(&[0x44, 0x89], &180_000.0f64.to_be_bytes()),
        );
        let entry = mkv_elem(&[0xAE], &mkv_elem(&[0x83], &[2])); // audio
        let tracks = mkv_elem(&[0x16, 0x54, 0xAE, 0x6B], &entry);

        let mut seg_body = info;
        seg_body.extend_from_slice(&tracks);
        let mut data = ebml;
        data.extend_from_slice(&mkv_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body));
        let file = write_temp(&data);
        assert_eq!(probe_video_duration(file.path()), None);
    }

    #[test]
    fn avi_video_and_audio_only() {
        let video = write_temp(&avi_fixture(b"vids"));
        assert_eq!(probe_video_duration(video.path()), Some(600));

        let audio = write_temp(&avi_fixture(b"auds"));
        assert_eq!(probe_video_duration(audio.path()), None);
    }

    #[test]
    fn malformed_empty_and_text_files_return_none() {
        for sample in [
            &b""[..],
            b"hello world, not a video",
            b"\x1A\x45\xDF\xA3\x01", // truncated EBML
            b"RIFF\x04\x00\x00\x00AVI ",
            b"\x00\x00\x00\x04ftyp", // invalid box size < 8
        ] {
            let file = write_temp(sample);
            assert_eq!(probe_video_duration(file.path()), None);
        }
    }
}
