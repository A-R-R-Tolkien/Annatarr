//! Host-computed subtitle file hashes (OpenSubtitles, Napiprojekt, Shooter, AniDB/eD2k).
//!
//! Pure-Rust RFC 1321 MD5 and RFC 1320 MD4 are implemented inline so no new
//! external crate dependencies are required.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};

const OS_CHUNK_BYTES: usize = 65_536;
const NAPIPROJEKT_BYTES: usize = 10 * 1024 * 1024;
const SHOOTER_CHUNK_BYTES: usize = 4_096;
const ED2K_CHUNK_BYTES: usize = 9_728_000;

/// All host-computed hashes passed to sidecar providers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileHashes {
    pub opensubtitles: Option<String>,
    pub napiprojekt: Option<String>,
    pub shooter: Option<String>,
    pub ed2k: Option<String>,
}

/// Computes OpenSubtitles, Napiprojekt, Shooter, and AniDB/eD2k hashes for `path`.
pub fn compute_file_hashes(path: &Path) -> Result<FileHashes> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open '{}' for hashing", path.display()))?;
    let size = file.metadata()?.len();

    let opensubtitles = compute_opensubtitles_from_file(&mut file, size)?;
    let napiprojekt = compute_napiprojekt_from_file(&mut file, size)?;
    let shooter = compute_shooter_from_file(&mut file, size)?;
    let ed2k = compute_ed2k_from_file(&mut file, size)?;

    Ok(FileHashes {
        opensubtitles,
        napiprojekt,
        shooter,
        ed2k,
    })
}

fn compute_opensubtitles_from_file(file: &mut File, size: u64) -> Result<Option<String>> {
    if size < OS_CHUNK_BYTES as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut head = vec![0u8; OS_CHUNK_BYTES];
    file.read_exact(&mut head)?;

    file.seek(SeekFrom::End(-(OS_CHUNK_BYTES as i64)))?;
    let mut tail = vec![0u8; OS_CHUNK_BYTES];
    file.read_exact(&mut tail)?;

    let mut hash = size;
    for chunk in head.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().expect("8-byte chunk")));
    }
    for chunk in tail.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().expect("8-byte chunk")));
    }
    Ok(Some(format!("{hash:016x}")))
}

fn compute_napiprojekt_from_file(file: &mut File, size: u64) -> Result<Option<String>> {
    if size == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut remaining = size.min(NAPIPROJEKT_BYTES as u64) as usize;
    let mut buf = vec![0u8; remaining.min(64 * 1024)];
    let mut hasher = Md5::new();
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n;
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

fn compute_shooter_from_file(file: &mut File, size: u64) -> Result<Option<String>> {
    if size < 8_192 {
        return Ok(None);
    }
    let offsets = [4_096u64, (size / 3) * 2, size / 3, size - 8_192];
    let mut buf = [0u8; SHOOTER_CHUNK_BYTES];
    let mut parts = Vec::with_capacity(4);
    for offset in offsets {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf)?;
        parts.push(hex::encode(md5(&buf)));
    }
    Ok(Some(parts.join(";")))
}

fn compute_ed2k_from_file(file: &mut File, size: u64) -> Result<Option<String>> {
    if size == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut chunk_digests = Vec::new();
    let mut remaining = size;
    let mut chunk_rem = ED2K_CHUNK_BYTES as u64;
    let mut hasher = Md4::new();

    while remaining > 0 {
        let to_read = remaining.min(chunk_rem).min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
        chunk_rem -= n as u64;
        if chunk_rem == 0 {
            chunk_digests.push(hasher.finalize());
            hasher = Md4::new();
            chunk_rem = ED2K_CHUNK_BYTES as u64;
        }
    }

    if size < ED2K_CHUNK_BYTES as u64 {
        return Ok(Some(hex::encode(hasher.finalize())));
    }
    if chunk_rem != ED2K_CHUNK_BYTES as u64 {
        chunk_digests.push(hasher.finalize());
    } else {
        // Exact multiple of ED2K chunk size: append MD4 of empty block.
        chunk_digests.push(md4(&[]));
    }

    let mut final_hasher = Md4::new();
    for digest in &chunk_digests {
        final_hasher.update(digest);
    }
    Ok(Some(hex::encode(final_hasher.finalize())))
}

/// Pure-Rust RFC 1321 MD5 hasher.
pub struct Md5 {
    state: [u32; 4],
    count: u64,
    buffer: [u8; 64],
    buf_len: usize,
}

impl Md5 {
    pub fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            count: 0,
            buffer: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.count = self.count.wrapping_add(data.len() as u64);
        let mut offset = 0;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buffer[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            offset += take;
            if self.buf_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while offset + 64 <= data.len() {
            let block: [u8; 64] = data[offset..offset + 64].try_into().expect("64 bytes");
            self.compress(&block);
            offset += 64;
        }
        if offset < data.len() {
            let rem = data.len() - offset;
            self.buffer[..rem].copy_from_slice(&data[offset..]);
            self.buf_len = rem;
        }
    }

    pub fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.count.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            let need = 64 - self.buf_len;
            self.update(&pad[..need]);
        }
        let pad = [0u8; 56];
        let need = 56 - self.buf_len;
        self.update(&pad[..need]);
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee, 0xf57c_0faf, 0x4787_c62a,
            0xa830_4613, 0xfd46_9501, 0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be,
            0x6b90_1122, 0xfd98_7193, 0xa679_438e, 0x49b4_0821, 0xf61e_2562, 0xc040_b340,
            0x265e_5a51, 0xe9b6_c7aa, 0xd62f_105d, 0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8,
            0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed, 0xa9e3_e905, 0xfcef_a3f8,
            0x676f_02d9, 0x8d2a_4c8a, 0xfffa_3942, 0x8771_f681, 0x6d9d_6122, 0xfde5_380c,
            0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70, 0x289b_7ec6, 0xeaa1_27fa,
            0xd4ef_3085, 0x0488_1d05, 0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665,
            0xf429_2244, 0x432a_ff97, 0xab94_23a7, 0xfc93_a039, 0x655b_59c3, 0x8f0c_cc92,
            0xffef_f47d, 0x8584_5dd1, 0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1,
            0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb, 0xeb86_d391,
        ];

        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(block[i * 4..(i + 1) * 4].try_into().expect("4 bytes"));
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

impl Default for Md5 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(data);
    h.finalize()
}

/// Pure-Rust RFC 1320 MD4 hasher (used for AniDB/eD2k hashes).
pub struct Md4 {
    state: [u32; 4],
    count: u64,
    buffer: [u8; 64],
    buf_len: usize,
}

impl Md4 {
    pub fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            count: 0,
            buffer: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.count = self.count.wrapping_add(data.len() as u64);
        let mut offset = 0;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buffer[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            offset += take;
            if self.buf_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while offset + 64 <= data.len() {
            let block: [u8; 64] = data[offset..offset + 64].try_into().expect("64 bytes");
            self.compress(&block);
            offset += 64;
        }
        if offset < data.len() {
            let rem = data.len() - offset;
            self.buffer[..rem].copy_from_slice(&data[offset..]);
            self.buf_len = rem;
        }
    }

    pub fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.count.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            let need = 64 - self.buf_len;
            self.update(&pad[..need]);
        }
        let pad = [0u8; 56];
        let need = 56 - self.buf_len;
        self.update(&pad[..need]);
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut x = [0u32; 16];
        for i in 0..16 {
            x[i] = u32::from_le_bytes(block[i * 4..(i + 1) * 4].try_into().expect("4 bytes"));
        }
        let [mut a, mut b, mut c, mut d] = self.state;

        #[inline]
        fn f(x: u32, y: u32, z: u32) -> u32 {
            (x & y) | ((!x) & z)
        }
        #[inline]
        fn g(x: u32, y: u32, z: u32) -> u32 {
            (x & y) | (x & z) | (y & z)
        }
        #[inline]
        fn h(x: u32, y: u32, z: u32) -> u32 {
            x ^ y ^ z
        }

        // Round 1
        let r1_idx = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let r1_s = [3, 7, 11, 19];
        for i in 0..4 {
            let k = i * 4;
            a = a.wrapping_add(f(b, c, d)).wrapping_add(x[r1_idx[k]]).rotate_left(r1_s[0]);
            d = d.wrapping_add(f(a, b, c)).wrapping_add(x[r1_idx[k + 1]]).rotate_left(r1_s[1]);
            c = c.wrapping_add(f(d, a, b)).wrapping_add(x[r1_idx[k + 2]]).rotate_left(r1_s[2]);
            b = b.wrapping_add(f(c, d, a)).wrapping_add(x[r1_idx[k + 3]]).rotate_left(r1_s[3]);
        }

        // Round 2
        let r2_s = [3, 5, 9, 13];
        for i in 0..4 {
            a = a
                .wrapping_add(g(b, c, d))
                .wrapping_add(x[i])
                .wrapping_add(0x5a82_7999)
                .rotate_left(r2_s[0]);
            d = d
                .wrapping_add(g(a, b, c))
                .wrapping_add(x[i + 4])
                .wrapping_add(0x5a82_7999)
                .rotate_left(r2_s[1]);
            c = c
                .wrapping_add(g(d, a, b))
                .wrapping_add(x[i + 8])
                .wrapping_add(0x5a82_7999)
                .rotate_left(r2_s[2]);
            b = b
                .wrapping_add(g(c, d, a))
                .wrapping_add(x[i + 12])
                .wrapping_add(0x5a82_7999)
                .rotate_left(r2_s[3]);
        }

        // Round 3
        let r3_order = [0, 2, 1, 3];
        let r3_s = [3, 9, 11, 15];
        for &i in &r3_order {
            a = a
                .wrapping_add(h(b, c, d))
                .wrapping_add(x[i])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(r3_s[0]);
            d = d
                .wrapping_add(h(a, b, c))
                .wrapping_add(x[i + 8])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(r3_s[1]);
            c = c
                .wrapping_add(h(d, a, b))
                .wrapping_add(x[i + 4])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(r3_s[2]);
            b = b
                .wrapping_add(h(c, d, a))
                .wrapping_add(x[i + 12])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(r3_s[3]);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

impl Default for Md4 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn md4(data: &[u8]) -> [u8; 16] {
    let mut h = Md4::new();
    h.update(data);
    h.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn md5_rfc_1321_vectors() {
        assert_eq!(hex::encode(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex::encode(md5(b"a")), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(hex::encode(md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex::encode(md5(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            hex::encode(md5(b"abcdefghijklmnopqrstuvwxyz")),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }

    #[test]
    fn md4_rfc_1320_vectors() {
        assert_eq!(hex::encode(md4(b"")), "31d6cfe0d16ae931b73c59d7e0c089c0");
        assert_eq!(hex::encode(md4(b"a")), "bde52cb31de33e46245e05fbdbd6fb24");
        assert_eq!(hex::encode(md4(b"abc")), "a448017aaf21d8525fc10ae87aa6729d");
        assert_eq!(
            hex::encode(md4(b"message digest")),
            "d9130a8164549fe818874806e1c7014b"
        );
        assert_eq!(
            hex::encode(md4(b"abcdefghijklmnopqrstuvwxyz")),
            "d79e1c308aa5bbcdeea8ed63df412da9"
        );
    }

    #[test]
    fn computes_all_four_hashes_on_temp_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.mkv");
        let mut data = vec![0u8; 131_072];
        data[0] = 1;
        data[65_536] = 2;
        fs::write(&path, &data)?;

        let hashes = compute_file_hashes(&path)?;
        assert_eq!(hashes.opensubtitles.as_deref(), Some("0000000000020003"));
        assert_eq!(hashes.napiprojekt.as_deref(), Some(hex::encode(md5(&data)).as_str()));
        assert_eq!(hashes.ed2k.as_deref(), Some(hex::encode(md4(&data)).as_str()));

        let size = data.len() as u64;
        let expected_shooter = [4_096u64, (size / 3) * 2, size / 3, size - 8_192]
            .into_iter()
            .map(|off| hex::encode(md5(&data[off as usize..off as usize + 4_096])))
            .collect::<Vec<_>>()
            .join(";");
        assert_eq!(hashes.shooter.as_deref(), Some(expected_shooter.as_str()));
        Ok(())
    }

    #[test]
    fn small_file_returns_none_for_size_gated_hashes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tiny.mkv");
        fs::write(&path, b"hello")?;
        let hashes = compute_file_hashes(&path)?;
        assert!(hashes.opensubtitles.is_none());
        assert!(hashes.shooter.is_none());
        assert_eq!(hashes.napiprojekt.as_deref(), Some(hex::encode(md5(b"hello")).as_str()));
        assert_eq!(hashes.ed2k.as_deref(), Some(hex::encode(md4(b"hello")).as_str()));
        Ok(())
    }
}
