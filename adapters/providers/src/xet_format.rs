//! Binary Xet xorb decoding, compression transforms, and keyed-BLAKE3 Merkle
//! hashing matching Hugging Face `xet-core` (FP-161).

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};

/// Keyed BLAKE3 domain key for individual Xet data chunks (`DATA_KEY`).
pub const DATA_KEY: [u8; 32] = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];

/// Keyed BLAKE3 domain key for Xet Merkle tree internal nodes (`INTERNAL_NODE_KEY`).
pub const INTERNAL_NODE_KEY: [u8; 32] = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];

/// Keyed BLAKE3 domain key for final file hashes (32 zero bytes).
pub const FILE_HASH_KEY: [u8; 32] = [0u8; 32];

const MERKLE_MEAN_FANOUT: u64 = 4;
const MERKLE_MAX_FANOUT: usize = 9;
const XORB_CHUNK_HEADER_LEN: usize = 8;

/// Compression scheme recorded in each 8-byte `CASChunkHeader`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionScheme {
    None = 0,
    Lz4 = 1,
    ByteGrouping4Lz4 = 2,
}

impl CompressionScheme {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::None),
            1 => Some(Self::Lz4),
            2 => Some(Self::ByteGrouping4Lz4),
            _ => None,
        }
    }
}

/// Computes the Xet keyed-BLAKE3 chunk hash (`DATA_KEY`).
pub fn compute_chunk_hash(data: &[u8]) -> [u8; 32] {
    *blake3::keyed_hash(&DATA_KEY, data).as_bytes()
}

/// Formats a 32-byte Xet `MerkleHash` into its 64-character lowercase hex
/// representation (four 8-byte little-endian `u64` words formatted big-endian).
pub fn xet_hash_to_hex(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for limb in bytes.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*limb);
        let _ = write!(&mut out, "{word:016x}");
    }
    out
}

/// Parses a 64-character Xet `MerkleHash` hex string (four 16-hex `u64` words
/// stored little-endian into 32 bytes).
pub fn xet_hash_from_hex(text: &str) -> Option<[u8; 32]> {
    let trimmed = text.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..4 {
        let word = u64::from_str_radix(&trimmed[i * 16..(i + 1) * 16], 16).ok()?;
        out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
    }
    Some(out)
}

fn next_merge_cut(nodes: &[([u8; 32], u64)]) -> usize {
    if nodes.len() <= 2 {
        return nodes.len();
    }
    let limit = nodes.len().min(MERKLE_MAX_FANOUT);
    for (i, (hash, _)) in nodes.iter().enumerate().take(limit).skip(2) {
        let tail = u64::from_le_bytes(hash[24..32].try_into().expect("8-byte tail"));
        if tail % MERKLE_MEAN_FANOUT == 0 {
            return i + 1;
        }
    }
    limit
}

fn hash_internal_node(children: &[([u8; 32], u64)]) -> ([u8; 32], u64) {
    let mut buf = String::with_capacity(children.len() * 80);
    let mut total: u64 = 0;
    for (hash, len) in children {
        let _ = writeln!(&mut buf, "{} : {}", xet_hash_to_hex(hash), len);
        total = total.saturating_add(*len);
    }
    let digest: [u8; 32] = *blake3::keyed_hash(&INTERNAL_NODE_KEY, buf.as_bytes()).as_bytes();
    (digest, total)
}

/// Computes the Xet aggregated Merkle tree root over `(chunk_hash, chunk_len)`
/// pairs. This is the exact Xorb Merkle hash (`xorb_hash`).
pub fn compute_merkle_root(chunks: &[([u8; 32], u64)]) -> [u8; 32] {
    if chunks.is_empty() {
        return [0u8; 32];
    }
    if chunks.len() == 1 {
        return chunks[0].0;
    }
    let mut level: Vec<([u8; 32], u64)> = chunks.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let mut pos = 0;
        while pos < level.len() {
            let cut = next_merge_cut(&level[pos..]);
            next.push(hash_internal_node(&level[pos..pos + cut]));
            pos += cut;
        }
        level = next;
    }
    level[0].0
}

/// Computes the Xet xorb Merkle hash over all chunks of a xorb.
pub fn compute_xorb_hash(chunks: &[([u8; 32], u64)]) -> [u8; 32] {
    compute_merkle_root(chunks)
}

/// Computes the Xet file hash over all chunks of a reconstructed file:
/// `blake3::keyed_hash(FILE_HASH_KEY, merkle_root(chunks))`.
pub fn compute_file_hash(chunks: &[([u8; 32], u64)]) -> [u8; 32] {
    let root = compute_merkle_root(chunks);
    *blake3::keyed_hash(&FILE_HASH_KEY, &root).as_bytes()
}

/// Reverses the ByteGrouping4 (BG4) 4-lane split transform back into original
/// byte order. Remainder bytes (`len % 4`) are distributed one each to the
/// leading groups (`0..rem`).
pub fn bg4_regroup(grouped: &[u8]) -> Vec<u8> {
    let len = grouped.len();
    let split = len / 4;
    let rem = len % 4;
    let g0_len = split + usize::from(rem > 0);
    let g1_len = split + usize::from(rem > 1);
    let g2_len = split + usize::from(rem > 2);

    let g0 = &grouped[0..g0_len];
    let g1 = &grouped[g0_len..g0_len + g1_len];
    let g2 = &grouped[g0_len + g1_len..g0_len + g1_len + g2_len];
    let g3 = &grouped[g0_len + g1_len + g2_len..len];

    let mut out = vec![0u8; len];
    for k in 0..split {
        let base = k * 4;
        out[base] = g0[k];
        out[base + 1] = g1[k];
        out[base + 2] = g2[k];
        out[base + 3] = g3[k];
    }
    let tail = split * 4;
    if rem > 0 {
        out[tail] = g0[split];
    }
    if rem > 1 {
        out[tail + 1] = g1[split];
    }
    if rem > 2 {
        out[tail + 2] = g2[split];
    }
    out
}

/// Forward ByteGrouping4 transform (used by tests and fixture builders).
pub fn bg4_split(input: &[u8]) -> Vec<u8> {
    let len = input.len();
    let split = len / 4;
    let rem = len % 4;
    let g0_len = split + usize::from(rem > 0);
    let g1_len = split + usize::from(rem > 1);
    let g2_len = split + usize::from(rem > 2);

    let mut out = vec![0u8; len];
    let (g0, rest) = out.split_at_mut(g0_len);
    let (g1, rest) = rest.split_at_mut(g1_len);
    let (g2, g3) = rest.split_at_mut(g2_len);

    for k in 0..split {
        let base = k * 4;
        g0[k] = input[base];
        g1[k] = input[base + 1];
        g2[k] = input[base + 2];
        g3[k] = input[base + 3];
    }
    let tail = split * 4;
    if rem > 0 {
        g0[split] = input[tail];
    }
    if rem > 1 {
        g1[split] = input[tail + 1];
    }
    if rem > 2 {
        g2[split] = input[tail + 2];
    }
    out
}

/// Encodes one raw chunk into the binary Xorb chunk framing (8-byte
/// `CASChunkHeader` + compressed payload). Used for tests and fixtures.
pub fn encode_xorb_chunk(data: &[u8], scheme: CompressionScheme) -> Result<Vec<u8>, String> {
    if data.is_empty() || data.len() > 0x00ff_ffff {
        return Err(format!("chunk length {} out of 24-bit bounds", data.len()));
    }
    let compressed: Vec<u8> = match scheme {
        CompressionScheme::None => data.to_vec(),
        CompressionScheme::Lz4 => {
            let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
            enc.write_all(data)
                .map_err(|err| format!("xorb LZ4 frame encode failed: {err}"))?;
            enc.finish()
                .map_err(|err| format!("xorb LZ4 frame finish failed: {err}"))?
        }
        CompressionScheme::ByteGrouping4Lz4 => {
            let grouped = bg4_split(data);
            let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
            enc.write_all(&grouped)
                .map_err(|err| format!("xorb BG4-LZ4 frame encode failed: {err}"))?;
            enc.finish()
                .map_err(|err| format!("xorb BG4-LZ4 frame finish failed: {err}"))?
        }
    };
    if compressed.len() > 0x00ff_ffff {
        return Err(format!(
            "compressed chunk length {} out of 24-bit bounds",
            compressed.len()
        ));
    }
    let c_len = (compressed.len() as u32).to_le_bytes();
    let u_len = (data.len() as u32).to_le_bytes();
    let mut out = Vec::with_capacity(XORB_CHUNK_HEADER_LEN + compressed.len());
    out.push(0u8); // version 0
    out.extend_from_slice(&c_len[0..3]);
    out.push(scheme as u8);
    out.extend_from_slice(&u_len[0..3]);
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decodes a binary xorb byte range into its uncompressed chunks, enforcing
/// strict framing, version, compression, chunk count, per-chunk size, and
/// aggregate uncompressed size bounds before decompressing each chunk.
pub fn decode_xorb_chunks(
    bytes: &[u8],
    expected_chunks: usize,
    max_chunk_bytes: usize,
    max_total_uncompressed_bytes: usize,
) -> Result<Vec<Vec<u8>>, String> {
    let mut chunks = Vec::with_capacity(expected_chunks);
    let mut cursor = 0usize;
    let mut total_uncompressed = 0usize;

    while cursor < bytes.len() {
        if chunks.len() >= expected_chunks {
            return Err(format!(
                "xorb payload contains trailing bytes after {expected_chunks} expected chunks"
            ));
        }
        if bytes.len() - cursor < XORB_CHUNK_HEADER_LEN {
            return Err(format!(
                "truncated xorb chunk header at byte offset {cursor}"
            ));
        }
        let header = &bytes[cursor..cursor + XORB_CHUNK_HEADER_LEN];
        cursor += XORB_CHUNK_HEADER_LEN;

        let version = header[0];
        if version != 0 {
            return Err(format!("unsupported xorb chunk header version {version}"));
        }
        let compressed_size = u32::from_le_bytes([header[1], header[2], header[3], 0]) as usize;
        let scheme = CompressionScheme::from_byte(header[4])
            .ok_or_else(|| format!("unsupported xorb compression scheme {}", header[4]))?;
        let uncompressed_size = u32::from_le_bytes([header[5], header[6], header[7], 0]) as usize;

        if uncompressed_size == 0 || uncompressed_size > max_chunk_bytes {
            return Err(format!(
                "xorb chunk uncompressed_size {uncompressed_size} out of bounds (1..={max_chunk_bytes})"
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(uncompressed_size)
            .filter(|&sum| sum <= max_total_uncompressed_bytes)
            .ok_or_else(|| {
                format!(
                    "xorb aggregate uncompressed size exceeds {max_total_uncompressed_bytes} byte limit"
                )
            })?;
        if bytes.len() - cursor < compressed_size {
            return Err(format!(
                "truncated xorb chunk payload: need {compressed_size} bytes, have {}",
                bytes.len() - cursor
            ));
        }
        let payload = &bytes[cursor..cursor + compressed_size];
        cursor += compressed_size;

        let decoded = match scheme {
            CompressionScheme::None => {
                if compressed_size != uncompressed_size {
                    return Err(format!(
                        "uncompressed xorb chunk length mismatch: compressed {compressed_size} != uncompressed {uncompressed_size}"
                    ));
                }
                payload.to_vec()
            }
            CompressionScheme::Lz4 => decompress_lz4_frame_bounded(payload, uncompressed_size)
                .map_err(|err| format!("xorb LZ4 decompression failed: {err}"))?,
            CompressionScheme::ByteGrouping4Lz4 => {
                let grouped = decompress_lz4_frame_bounded(payload, uncompressed_size)
                    .map_err(|err| format!("xorb BG4-LZ4 decompression failed: {err}"))?;
                bg4_regroup(&grouped)
            }
        };
        chunks.push(decoded);
    }

    if chunks.len() != expected_chunks {
        return Err(format!(
            "xorb range decoded {} chunks, expected {expected_chunks}",
            chunks.len()
        ));
    }
    Ok(chunks)
}

/// Decompresses an LZ4 frame payload into an exact `expected_size` buffer,
/// refusing oversized or truncated streams without unbounded allocation.
fn decompress_lz4_frame_bounded(payload: &[u8], expected_size: usize) -> Result<Vec<u8>, String> {
    let mut decoder = lz4_flex::frame::FrameDecoder::new(payload);
    let mut out = Vec::with_capacity(expected_size);
    let mut limited = (&mut decoder).take((expected_size as u64) + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|err| err.to_string())?;
    if out.len() != expected_size {
        return Err(format!(
            "output length {} != header uncompressed_size {expected_size}",
            out.len()
        ));
    }
    Ok(out)
}

/// Encodes a xorb chunk manifest (`[(chunk_hash, chunk_len)]`) for storage in
/// `ContentCache` under `ContentId::XetXorbManifest(xorb_hash)`.
/// Format: 4-byte magic `b"FXM1"`, 4-byte LE entry count, then `count` records
/// of 32-byte chunk hash + 4-byte LE chunk length.
pub fn encode_xorb_manifest(entries: &[([u8; 32], u64)]) -> Option<Vec<u8>> {
    let count = u32::try_from(entries.len()).ok()?;
    let mut out = Vec::with_capacity(8 + entries.len() * 36);
    out.extend_from_slice(b"FXM1");
    out.extend_from_slice(&count.to_le_bytes());
    for (hash, len) in entries {
        let len32 = u32::try_from(*len).ok()?;
        out.extend_from_slice(hash);
        out.extend_from_slice(&len32.to_le_bytes());
    }
    Some(out)
}

/// Decodes a stored xorb chunk manifest.
pub fn decode_xorb_manifest(bytes: &[u8], max_entries: usize) -> Option<Vec<([u8; 32], u64)>> {
    if bytes.len() < 8 || &bytes[0..4] != b"FXM1" {
        return None;
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    if count == 0 || count > max_entries || bytes.len() != 8 + count * 36 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for slot in bytes[8..].as_chunks::<36>().0 {
        let hash: [u8; 32] = slot[0..32].try_into().ok()?;
        let len = u32::from_le_bytes(slot[32..36].try_into().ok()?) as u64;
        if len == 0 {
            return None;
        }
        out.push((hash, len));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xet_hash_hex_round_trips_little_endian_u64_limbs() {
        let mut raw = [0u8; 32];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = i as u8;
        }
        let hex = xet_hash_to_hex(&raw);
        assert_eq!(
            hex,
            "07060504030201000f0e0d0c0b0a090817161514131211101f1e1d1c1b1a1918"
        );
        assert_eq!(xet_hash_from_hex(&hex), Some(raw));
    }

    #[test]
    fn bg4_round_trips_all_remainders() {
        for len in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 13, 1023, 4096] {
            let original: Vec<u8> = (0..len).map(|i| ((i * 37 + 11) % 251) as u8).collect();
            let grouped = bg4_split(&original);
            assert_eq!(grouped.len(), original.len());
            assert_eq!(bg4_regroup(&grouped), original, "failed for len={len}");
        }
    }

    #[test]
    fn xorb_chunk_codec_handles_none_lz4_and_bg4_lz4() {
        let c0 = b"hello uncompressed xet chunk".to_vec();
        let c1 = b"repeating pattern ".repeat(64);
        let c2: Vec<u8> = (0..1027).map(|i| (i % 199) as u8).collect();

        let mut xorb = Vec::new();
        xorb.extend_from_slice(&encode_xorb_chunk(&c0, CompressionScheme::None).unwrap());
        xorb.extend_from_slice(&encode_xorb_chunk(&c1, CompressionScheme::Lz4).unwrap());
        xorb.extend_from_slice(
            &encode_xorb_chunk(&c2, CompressionScheme::ByteGrouping4Lz4).unwrap(),
        );

        let decoded = decode_xorb_chunks(&xorb, 3, 16 * 1024 * 1024, 128 * 1024 * 1024).unwrap();
        assert_eq!(decoded, vec![c0, c1, c2]);

        // Aggregate uncompressed cap rejects decompression bombs before inflating.
        assert!(decode_xorb_chunks(&xorb, 3, 16 * 1024 * 1024, 1024).is_err());

        // Reject '+' inside hex limbs.
        assert_eq!(
            xet_hash_from_hex("+000000000000001000000000000000000000000000000000000000000000000"),
            None
        );
    }

    #[test]
    fn xorb_manifest_round_trips_and_rejects_truncation() {
        let entries = vec![
            (compute_chunk_hash(b"alpha"), 5u64),
            (compute_chunk_hash(b"beta!"), 5u64),
        ];
        let encoded = encode_xorb_manifest(&entries).unwrap();
        assert_eq!(decode_xorb_manifest(&encoded, 16), Some(entries));
        assert_eq!(
            decode_xorb_manifest(&encoded[..encoded.len() - 1], 16),
            None
        );
    }
}
