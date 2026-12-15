//! A mode byte, little-endian u32 length, BLAKE3 of the target, BLAKE3 of
//! the base in dictionary mode, then exactly one zstd frame. The caller
//! still checks the decoded request or manifest against its operation.

use fabric_core::id::ChunkId;
use zstd::bulk::{Compressor, Decompressor};
use zstd::zstd_safe::{self, FrameHeaderStatus, FrameType};

use super::{SyncError, bad};

const FULL: u8 = 0;
const DICTIONARY: u8 = 1;
pub(super) const MAX_RAW: usize = 4 << 20;
const HEADER_LEN: usize = 1 + 4 + 32;

pub(super) fn uses_base(packet: &[u8]) -> bool {
    packet.first() == Some(&DICTIONARY)
}

// zstd interprets bytes with this prefix as a trained dictionary. An
// arbitrary previous message must never be parsed as one.
fn usable(base: &[u8]) -> bool {
    !base.is_empty()
        && base.len() <= MAX_RAW
        && !base.starts_with(&zstd_safe::MAGIC_DICTIONARY.to_le_bytes())
}

pub(super) fn encode(raw: &[u8], base: Option<&[u8]>) -> Result<Vec<u8>, SyncError> {
    if raw.len() > MAX_RAW {
        return Err(bad("message too large to compress"));
    }
    let len = u32::try_from(raw.len()).map_err(|_| bad("message length overflow"))?;
    let base = base.filter(|bytes| usable(bytes));
    let frame = Compressor::with_dictionary(3, base.unwrap_or_default())
        .and_then(|mut c| c.compress(raw))
        .map_err(|_| bad("cannot compress message"))?;
    let mut packet =
        Vec::with_capacity(HEADER_LEN + 32 * usize::from(base.is_some()) + frame.len());
    packet.push(if base.is_some() { DICTIONARY } else { FULL });
    packet.extend_from_slice(&len.to_le_bytes());
    packet.extend_from_slice(&ChunkId::of(raw).to_bytes());
    if let Some(base) = base {
        packet.extend_from_slice(&ChunkId::of(base).to_bytes());
    }
    packet.extend_from_slice(&frame);
    Ok(packet)
}

/// Only a missing or stale dictionary warrants a retry. Check the frame
/// before consulting the cache, even when the cache is empty.
pub(super) fn decode(
    packet: &[u8],
    base: Option<&[u8]>,
    limit: usize,
) -> Result<Option<Vec<u8>>, SyncError> {
    let limit = limit.min(MAX_RAW);
    let short = || bad("truncated compressed message");
    let (&mode, rest) = packet.split_first().ok_or_else(short)?;
    let (len, rest) = rest.split_first_chunk::<4>().ok_or_else(short)?;
    let len = u32::from_le_bytes(*len) as usize;
    let (target, rest) = rest.split_first_chunk::<32>().ok_or_else(short)?;
    let (expected, frame) = match mode {
        FULL => (None, rest),
        DICTIONARY => {
            let (hash, frame) = rest.split_first_chunk::<32>().ok_or_else(short)?;
            (Some(hash), frame)
        }
        _ => return Err(bad("unknown compression mode")),
    };
    if len > limit || frame.len() > zstd_safe::compress_bound(len) {
        return Err(bad("compressed message exceeds its bound"));
    }
    let Ok(FrameHeaderStatus::Complete(header)) = zstd_safe::get_frame_header(frame) else {
        return Err(bad("invalid zstd frame header"));
    };
    if header.frameType != FrameType::ZSTD_frame
        || header.frameContentSize != len as u64
        || header.windowSize > limit as u64
        || header.dictID != 0
        || zstd_safe::find_frame_compressed_size(frame) != Ok(frame.len())
    {
        return Err(bad("expected one bounded zstd frame"));
    }
    let dictionary = if let Some(hash) = expected {
        let Some(base) =
            base.filter(|bytes| usable(bytes) && ChunkId::of(bytes).to_bytes() == *hash)
        else {
            return Ok(None);
        };
        base
    } else {
        &[]
    };
    let raw = Decompressor::with_dictionary(dictionary)
        .and_then(|mut d| d.decompress(frame, len))
        .map_err(|_| bad("cannot decompress message"))?;
    if raw.len() != len || ChunkId::of(&raw).to_bytes() != *target {
        return Err(bad(
            "compressed message does not match its length or digest",
        ));
    }
    Ok(Some(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_edit_uses_the_verified_base() {
        let base: Vec<_> = (0..=u16::MAX).flat_map(u16::to_le_bytes).collect();
        let mut raw = base.clone();
        raw[123] ^= 1;
        let full = encode(&raw, None).unwrap();
        let delta = encode(&raw, Some(&base)).unwrap();
        assert!(!uses_base(&full));
        assert!(uses_base(&delta));
        assert!(delta.len() < full.len());
        assert_eq!(decode(&delta, None, MAX_RAW).unwrap(), None);
        assert_eq!(decode(&delta, Some(&raw), MAX_RAW).unwrap(), None);
        for packet in [&full, &delta] {
            assert_eq!(
                decode(packet, Some(&base), MAX_RAW).unwrap().as_ref(),
                Some(&raw)
            );
            assert!(decode(packet, Some(&base), raw.len() - 1).is_err());
        }
    }

    #[test]
    fn a_bad_packet_is_not_a_cache_miss() {
        let base = b"previous message";
        for basis in [None, Some(base.as_slice())] {
            let packet = encode(b"message", basis).unwrap();
            for end in 0..packet.len() {
                assert!(decode(&packet[..end], None, MAX_RAW).is_err());
            }
            for index in [0, 1, 5, packet.len() - 1] {
                let mut bad = packet.clone();
                bad[index] ^= 0x80;
                assert!(decode(&bad, basis, MAX_RAW).is_err());
            }
            let mut trailing = packet;
            trailing.extend(zstd::bulk::compress(&[], 3).unwrap());
            assert!(decode(&trailing, None, MAX_RAW).is_err());
        }
    }

    #[test]
    fn rejects_oversized_windows_and_skippable_frames_even_for_empty_output() {
        let mut packet = encode(&[], None).unwrap();
        assert_eq!(decode(&packet, None, 0).unwrap(), Some(vec![]));
        packet.truncate(HEADER_LEN);
        // Non-single-segment frame, 8 MiB window, explicit zero size,
        // one final empty raw block.
        packet.extend(zstd_safe::MAGICNUMBER.to_le_bytes());
        packet.extend([0x80, 13 << 3, 0, 0, 0, 0, 1, 0, 0]);
        assert!(decode(&packet, None, usize::MAX).is_err());
        packet[HEADER_LEN + 5] = 12 << 3;
        assert_eq!(decode(&packet, None, MAX_RAW).unwrap(), Some(vec![]));
        packet.truncate(HEADER_LEN);
        packet.extend(zstd_safe::MAGIC_SKIPPABLE_START.to_le_bytes());
        packet.extend([0; 4]);
        assert!(decode(&packet, None, MAX_RAW).is_err());
    }

    #[test]
    fn full_packets_cover_the_limit_and_unusable_dictionary_bytes() {
        let magic = zstd_safe::MAGIC_DICTIONARY.to_le_bytes();
        let mut raw = vec![1; MAX_RAW];
        let packet = encode(&raw, Some(&magic)).unwrap();
        assert!(!uses_base(&packet));
        assert_eq!(decode(&packet, None, MAX_RAW).unwrap().as_ref(), Some(&raw));
        raw.push(1);
        assert!(encode(&raw, None).is_err());
    }
}
