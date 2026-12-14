//! Message-body compression (negotiated via STARTUP @24, per-frame flag @18).
//!
//! Wire contract, verified against a DM 8.1.2.128 server (2026-12) and
//! cross-checked against the official Go driver (go-dm 8.1.5.88, a.go:63-135,
//! f.go):
//!
//! - STARTUP request header @24 (i32 LE): compress mode — 0 = off (default),
//!   1 = always compress, 2 = smart (bodies > 8192 bytes only).
//! - The STARTUP message itself is NEVER compressed (a.go:65: msg type 200
//!   short-circuits).
//! - A compressed frame sets header byte 18 to 1 and carries a body of
//!   `[u32 LE uncompressed length][zlib data]` (ULINT_SIZE = 4, zzn.go:57).
//! - This server build compresses response bodies with zlib regardless of the
//!   per-connection compressID declaration (login header @34); the Go driver
//!   additionally supports snappy when compressID = 1 — kept as an option.
//! - Smart mode accepts uncompressed writes of any size; the server only
//!   compresses large responses on its own initiative (flag-gated).

use crate::error::{Error, Result};

/// Compress negotiation mode requested at STARTUP (header @24, i32 LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressMode {
    /// No compression (server default).
    #[default]
    Off = 0,
    /// Compress every message body except STARTUP.
    Always = 1,
    /// Compress bodies larger than [`SMART_THRESHOLD`] only.
    Smart = 2,
}

/// Smart-mode threshold (Go Dm_build_426, zq.go:195).
pub const SMART_THRESHOLD: usize = 8192;

/// Compression algorithm (Go compressID: 0 = zlib/Dm_build_430, 1 = snappy/Dm_build_431).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressId {
    /// zlib (Go default, zq.go:203; also what the 8.1.2.128 server actually emits).
    #[default]
    Zlib = 0,
    /// snappy block format (Go f.go:7; requires a server that negotiates it).
    Snappy = 1,
}

/// Size of the uncompressed-length prefix on a compressed body (ULINT_SIZE, zzn.go:57).
pub const ULINT_SIZE: usize = 4;

/// Compress a message body per the wire contract: `[u32 LE raw length][zlib]`.
pub fn compress_body(raw: &[u8], id: CompressId) -> Result<Vec<u8>> {
    let compressed = match id {
        CompressId::Zlib => zlib_compress(raw)?,
        CompressId::Snappy => return Err(Error::LobStreamError(
            "snappy compression not compiled in; use CompressId::Zlib".into(),
        )),
    };
    let mut out = Vec::with_capacity(ULINT_SIZE + compressed.len());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decompress a message body flagged compressed (@18 == 1): `[u32 LE raw length][zlib]`.
pub fn decompress_body(body: &[u8], id: CompressId) -> Result<Vec<u8>> {
    if body.len() < ULINT_SIZE {
        return Err(Error::DecodeError("compressed body shorter than length prefix".into()));
    }
    let raw_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let payload = &body[ULINT_SIZE..];
    let raw = match id {
        CompressId::Zlib => zlib_decompress(payload)?,
        CompressId::Snappy => return Err(Error::DecodeError(
            "snappy decompression not compiled in; use CompressId::Zlib".into(),
        )),
    };
    if raw.len() != raw_len {
        return Err(Error::DecodeError(format!(
            "compressed body length mismatch: prefix {raw_len}, decompressed {}",
            raw.len()
        )));
    }
    Ok(raw)
}

fn zlib_compress(raw: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(raw)
        .map_err(|e| Error::LobStreamError(format!("zlib compress: {e}")))?;
    encoder
        .finish()
        .map_err(|e| Error::LobStreamError(format!("zlib compress finish: {e}")))
}

fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut decoder = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| Error::DecodeError(format!("zlib decompress: {e}")))?;
    Ok(out)
}

/// Standard CRC-32 (IEEE 802.3, init 0xFFFFFFFF, final XOR 0xFFFFFFFF) —
/// the message checksum the server enables via the STARTUP_RESPONSE @44
/// flag during the encrypted-login handshake (go-dm zq.go:829-845
/// `dm_build_486`).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFFFFFF;
    for b in data {
        crc ^= *b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB88320 & mask);
        }
    }
    crc ^ 0xFFFFFFFF
}

/// Whether an outgoing message body should be compressed
/// (Go a.go:63-76 dm_build_18).
pub fn should_compress(mode: CompressMode, msg_type: u8, body_len: usize) -> bool {
    if msg_type == crate::message::STARTUP {
        return false; // a.go:65 — handshake messages are never compressed
    }
    match mode {
        CompressMode::Off => false,
        CompressMode::Always => true,
        CompressMode::Smart => body_len > SMART_THRESHOLD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_zlib() {
        let raw = b"INSERT INTO t VALUES (1, 'hello compression')\x00".repeat(50);
        let body = compress_body(&raw, CompressId::Zlib).unwrap();
        assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize, raw.len());
        let dec = decompress_body(&body, CompressId::Zlib).unwrap();
        assert_eq!(dec, raw);
    }

    #[test]
    fn empty_body_roundtrip() {
        let body = compress_body(b"", CompressId::Zlib).unwrap();
        assert_eq!(body.len(), ULINT_SIZE + 8); // zlib of empty is 8 bytes
        assert_eq!(decompress_body(&body, CompressId::Zlib).unwrap(), b"");
    }

    #[test]
    fn length_mismatch_detected() {
        let mut body = compress_body(b"hello", CompressId::Zlib).unwrap();
        body[0] = 99; // corrupt the prefix
        assert!(decompress_body(&body, CompressId::Zlib).is_err());
    }

    #[test]
    fn crc32_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn policy_matches_go() {
        // STARTUP never compressed, even in Always mode
        assert!(!should_compress(CompressMode::Always, crate::message::STARTUP, 80));
        assert!(should_compress(CompressMode::Always, crate::message::LOGIN, 10));
        // Smart: threshold-gated
        assert!(!should_compress(CompressMode::Smart, crate::message::LOGIN, SMART_THRESHOLD));
        assert!(should_compress(CompressMode::Smart, crate::message::LOGIN, SMART_THRESHOLD + 1));
        // Off: never
        assert!(!should_compress(CompressMode::Off, crate::message::LOGIN, 99999));
    }
}
