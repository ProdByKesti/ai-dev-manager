//! Bounded wire envelope only; does not establish mapping ownership or synchronization.
use super::rendezvous::{ActiveRecord, Record, MAX_RECORD_BYTES};

const MAGIC: [u8; 4] = *b"ADMR";
const VERSION: u32 = 1;
const HEADER: usize = 12;
pub(super) const MAX_FRAME_BYTES: usize = HEADER + MAX_RECORD_BYTES;

/// Extract a bounded length from a private snapshot of a fixed-size mapping.
pub(super) fn frame_size(snapshot: &[u8]) -> Option<usize> {
    if snapshot.len() < HEADER || snapshot[..4] != MAGIC {
        return None;
    }
    if u32::from_le_bytes(snapshot[4..8].try_into().ok()?) != VERSION {
        return None;
    }
    let len = u32::from_le_bytes(snapshot[8..12].try_into().ok()?) as usize;
    if len == 0 || len > MAX_RECORD_BYTES {
        return None;
    }
    let total = HEADER.checked_add(len)?;
    (total <= snapshot.len()).then_some(total)
}

// The caller must pass a stable private snapshot after a verified publication.
// This parser alone does not establish freshness, authenticity or immutability.
pub(super) fn decode(frame: &[u8]) -> Option<Record> {
    if frame.len() < HEADER || frame.len() > MAX_FRAME_BYTES || frame[..4] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(frame[4..8].try_into().ok()?);
    let len = u32::from_le_bytes(frame[8..12].try_into().ok()?) as usize;
    if version != VERSION
        || len == 0
        || len > MAX_RECORD_BYTES
        || HEADER.checked_add(len)? != frame.len()
    {
        return None;
    }
    Record::decode(&frame[HEADER..])
}

/// Validate the full envelope before parsing and hashing its exact canonical record.
pub(super) fn decode_canonical_active(frame: &[u8]) -> Option<ActiveRecord> {
    decode(frame)?;
    Record::decode_canonical_active(&frame[HEADER..])
}

// Validate the existing versioned record before constructing an envelope.
pub(super) fn encode(record: &[u8]) -> Option<Vec<u8>> {
    Record::decode(record)?;
    let mut frame = Vec::with_capacity(HEADER + record.len());
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&VERSION.to_le_bytes());
    frame.extend_from_slice(&(record.len() as u32).to_le_bytes());
    frame.extend_from_slice(record);
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": 1, "generation": vec![1; 32], "session": vec![2; 32],
            "endpoint": vec![3; 32], "state": {"state": "inactive"}
        }))
        .unwrap()
    }

    #[test]
    fn synthetic_frame_round_trip() {
        let frame = encode(&sample()).unwrap();
        assert!(decode(&frame).is_some());
    }

    #[test]
    fn rejects_invalid_headers_lengths_and_records() {
        let original = encode(&sample()).unwrap();
        for end in 0..HEADER {
            assert!(decode(&original[..end]).is_none());
        }
        let mut bad = original.clone();
        bad[0] ^= 1;
        assert!(decode(&bad).is_none());
        let mut bad = original.clone();
        bad[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert!(decode(&bad).is_none());
        for len in [0u32, u32::MAX, (MAX_RECORD_BYTES + 1) as u32] {
            let mut bad = original.clone();
            bad[8..12].copy_from_slice(&len.to_le_bytes());
            assert!(decode(&bad).is_none());
        }
        let mut extra = original.clone();
        extra.push(0);
        assert!(decode(&extra).is_none());
        assert!(decode(&original[..original.len() - 1]).is_none());
        assert!(encode(br#"{"version":1}"#).is_none());
        let mut value: serde_json::Value = serde_json::from_slice(&sample()).unwrap();
        value["unexpected"] = serde_json::json!(true);
        assert!(encode(&serde_json::to_vec(&value).unwrap()).is_none());
    }

    #[test]
    fn snapshot_length_is_bounded_before_record_copy() {
        let mut snapshot = vec![0; MAX_FRAME_BYTES];
        assert!(frame_size(&snapshot).is_none());
        let frame = encode(&sample()).unwrap();
        snapshot[..frame.len()].copy_from_slice(&frame);
        assert_eq!(frame_size(&snapshot), Some(frame.len()));
        snapshot[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(frame_size(&snapshot).is_none());
        assert!(frame_size(&snapshot[..HEADER - 1]).is_none());
    }
}
