//! Data validation only. This module does not establish OS ownership or publish records.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const VERSION: u32 = 1;
pub(super) const MAX_RECORD_BYTES: usize = 16 * 1024;
const MAX_PROTECTED_KEY_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    version: u32,
    generation: [u8; 32],
    session: [u8; 32],
    endpoint: [u8; 32],
    state: State,
}

/// Validated canonical active record. These values still require OS and peer verification.
pub(super) struct ActiveRecord {
    pub(super) generation: [u8; 32],
    pub(super) session: [u8; 32],
    pub(super) endpoint: [u8; 32],
    pub(super) protected_key: Vec<u8>,
    pub(super) record_hash: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum State {
    Active { protected_key: Vec<u8> },
    Inactive,
}

impl Record {
    /// Construct a candidate record; this alone does not authorize publication.
    pub(super) fn active(
        generation: [u8; 32],
        session: [u8; 32],
        endpoint: [u8; 32],
        protected_key: Vec<u8>,
    ) -> Option<Self> {
        let record = Self {
            version: VERSION,
            generation,
            session,
            endpoint,
            state: State::Active { protected_key },
        };
        record.valid().then_some(record)
    }

    pub(super) fn encode(&self) -> Option<Vec<u8>> {
        if !self.valid() {
            return None;
        }
        let encoded = serde_json::to_vec(self).ok()?;
        (encoded.len() <= MAX_RECORD_BYTES).then_some(encoded)
    }

    fn valid(&self) -> bool {
        self.version == VERSION
            && self.generation != [0; 32]
            && self.session != [0; 32]
            && self.endpoint != [0; 32]
            && match &self.state {
                State::Active { protected_key } => {
                    !protected_key.is_empty() && protected_key.len() <= MAX_PROTECTED_KEY_BYTES
                }
                State::Inactive => true,
            }
    }

    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
            return None;
        }
        let record: Self = serde_json::from_slice(bytes).ok()?;
        record.valid().then_some(record)
    }

    /// Reject alternate JSON representations so both peers hash exactly the published bytes.
    pub(super) fn decode_canonical_active(bytes: &[u8]) -> Option<ActiveRecord> {
        let record = Self::decode(bytes)?;
        if record.encode()?.as_slice() != bytes {
            return None;
        }
        let State::Active { protected_key } = record.state else {
            return None;
        };
        Some(ActiveRecord {
            generation: record.generation,
            session: record.session,
            endpoint: record.endpoint,
            protected_key,
            record_hash: Sha256::digest(bytes).into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active() -> Record {
        Record {
            version: VERSION,
            generation: [1; 32],
            session: [2; 32],
            endpoint: [3; 32],
            state: State::Active {
                protected_key: vec![4; 64],
            },
        }
    }

    #[test]
    fn active_and_inactive_records_round_trip() {
        let mut record = active();
        assert!(Record::decode(&serde_json::to_vec(&record).unwrap()).is_some());
        record.state = State::Inactive;
        let encoded = serde_json::to_vec(&record).unwrap();
        assert!(Record::decode(&encoded).is_some());
        assert!(!String::from_utf8(encoded)
            .unwrap()
            .contains("protected_key"));
    }

    #[test]
    fn invalid_or_incomplete_records_are_rejected() {
        let mut record = active();
        record.version += 1;
        assert!(Record::decode(&serde_json::to_vec(&record).unwrap()).is_none());
        record = active();
        record.generation = [0; 32];
        assert!(Record::decode(&serde_json::to_vec(&record).unwrap()).is_none());
        record = active();
        record.state = State::Active {
            protected_key: Vec::new(),
        };
        assert!(Record::decode(&serde_json::to_vec(&record).unwrap()).is_none());
        assert!(Record::decode(br#"{"version":1,"state":"active"}"#).is_none());
        assert!(Record::decode(&vec![b' '; MAX_RECORD_BYTES + 1]).is_none());
    }

    #[test]
    fn active_constructor_rejects_invalid_fields_and_encodes_valid_record() {
        assert!(Record::active([0; 32], [2; 32], [3; 32], vec![4]).is_none());
        assert!(Record::active([1; 32], [0; 32], [3; 32], vec![4]).is_none());
        assert!(Record::active([1; 32], [2; 32], [0; 32], vec![4]).is_none());
        assert!(Record::active([1; 32], [2; 32], [3; 32], vec![]).is_none());
        assert!(Record::active(
            [1; 32],
            [2; 32],
            [3; 32],
            vec![4; MAX_PROTECTED_KEY_BYTES + 1]
        )
        .is_none());
        let record = Record::active([1; 32], [2; 32], [3; 32], vec![4; 64]).unwrap();
        assert!(Record::decode(&record.encode().unwrap()).is_some());
    }

    #[test]
    fn canonical_active_record_binds_exact_bytes_and_rejects_other_forms() {
        let record = Record::active([1; 32], [2; 32], [3; 32], vec![4; 64]).unwrap();
        let bytes = record.encode().unwrap();
        let decoded = Record::decode_canonical_active(&bytes).unwrap();
        assert_eq!(decoded.generation, [1; 32]);
        assert_eq!(decoded.session, [2; 32]);
        assert_eq!(decoded.endpoint, [3; 32]);
        assert_eq!(decoded.protected_key, vec![4; 64]);
        assert_eq!(
            decoded.record_hash,
            <[u8; 32]>::from(Sha256::digest(&bytes))
        );
        let mut noncanonical = bytes.clone();
        noncanonical.push(b' ');
        assert!(Record::decode(&noncanonical).is_some());
        assert!(Record::decode_canonical_active(&noncanonical).is_none());
        let inactive = Record {
            state: State::Inactive,
            ..record
        }
        .encode()
        .unwrap();
        assert!(Record::decode_canonical_active(&inactive).is_none());
    }
}
