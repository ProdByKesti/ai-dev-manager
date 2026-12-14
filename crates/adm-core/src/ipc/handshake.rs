//! Mutual proof primitives. This module does not authenticate OS peer identities,
//! provide deadlines, or authorize dispatch; a transport must do all three.
use super::rendezvous::ActiveRecord;
use super::{proof, verify_proof, Role, Transcript, PROTOCOL_VERSION};
use std::io;

#[derive(Clone, Copy)]
pub(super) struct Binding {
    generation: [u8; 32],
    session: [u8; 32],
    endpoint: [u8; 32],
    record_hash: [u8; 32],
}

impl Binding {
    pub(super) fn from_record(record: &ActiveRecord) -> Self {
        Self {
            generation: record.generation,
            session: record.session,
            endpoint: record.endpoint,
            record_hash: record.record_hash,
        }
    }

    #[cfg(windows)]
    pub(super) fn matches_generation(&self, generation: &super::generation::Generation) -> bool {
        self.generation == generation.generation
            && self.session == generation.session
            && self.endpoint == generation.endpoint
    }

    pub(super) fn transcript(
        self,
        client_nonce: [u8; 32],
        server_nonce: [u8; 32],
    ) -> Option<Transcript> {
        if client_nonce == [0; 32] || server_nonce == [0; 32] {
            return None;
        }
        Some(Transcript {
            protocol_version: PROTOCOL_VERSION,
            generation: self.generation,
            session: self.session,
            endpoint: self.endpoint,
            record_hash: self.record_hash,
            client_nonce,
            server_nonce,
        })
    }
}

/// Failure to obtain an OS-generated nonce is a handshake failure, not a fallback.
pub(super) fn fresh_nonce() -> io::Result<[u8; 32]> {
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("nonce generation failed"))?;
    if nonce == [0; 32] {
        return Err(io::Error::other("invalid nonce"));
    }
    Ok(nonce)
}

/// Server proof is checked before the client emits its own proof.
pub(super) fn server_proof(
    key: &[u8; 32],
    binding: Binding,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
) -> Option<[u8; 32]> {
    Some(proof(
        key,
        Role::Server,
        &binding.transcript(client_nonce, server_nonce)?,
    ))
}

pub(super) fn client_proof(
    key: &[u8; 32],
    binding: Binding,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
    server_tag: &[u8],
) -> Option<[u8; 32]> {
    let transcript = binding.transcript(client_nonce, server_nonce)?;
    if !verify_proof(key, Role::Server, &transcript, server_tag) {
        return None;
    }
    Some(proof(key, Role::Client, &transcript))
}

pub(super) fn verify_client(
    key: &[u8; 32],
    binding: Binding,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
    client_tag: &[u8],
) -> bool {
    binding
        .transcript(client_nonce, server_nonce)
        .is_some_and(|transcript| verify_proof(key, Role::Client, &transcript, client_tag))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::rendezvous::Record;

    fn binding() -> Binding {
        let bytes = Record::active([1; 32], [2; 32], [3; 32], vec![4; 64])
            .unwrap()
            .encode()
            .unwrap();
        Binding::from_record(&Record::decode_canonical_active(&bytes).unwrap())
    }

    #[test]
    fn mutual_proofs_bind_record_and_reject_replay_and_role_confusion() {
        let key = [9; 32];
        let b = binding();
        let client = [10; 32];
        let server = [11; 32];
        let tag = server_proof(&key, b, client, server).unwrap();
        let reply = client_proof(&key, b, client, server, &tag).unwrap();
        assert!(verify_client(&key, b, client, server, &reply));
        assert!(!verify_client(&key, b, client, server, &tag));
        assert!(!verify_client(&key, b, client, [12; 32], &reply));
        assert!(client_proof(&key, b, client, server, &reply).is_none());
        assert!(client_proof(
            &key,
            Binding {
                record_hash: [8; 32],
                ..b
            },
            client,
            server,
            &tag
        )
        .is_none());
        assert!(client_proof(&[8; 32], b, client, server, &tag).is_none());
        assert!(server_proof(&key, b, [0; 32], server).is_none());
        assert!(server_proof(&key, b, client, [0; 32]).is_none());
    }

    #[test]
    fn synthetic_proof_exchange_then_typed_ping() {
        let key = [9; 32];
        let binding = binding();
        let client_nonce = [10; 32];
        let server_nonce = [11; 32];
        let server_tag = server_proof(&key, binding, client_nonce, server_nonce).unwrap();
        let client_tag =
            client_proof(&key, binding, client_nonce, server_nonce, &server_tag).unwrap();
        assert!(verify_client(
            &key,
            binding,
            client_nonce,
            server_nonce,
            &client_tag
        ));
        let request = super::super::client_protocol::ping_request(42).unwrap();
        let response = super::super::dispatch(&request).unwrap();
        let bytes = serde_json::to_vec(&response).unwrap();
        assert!(super::super::client_protocol::validate_ping_response(
            &bytes, 42
        ));
        assert!(!verify_client(
            &key,
            binding,
            client_nonce,
            server_nonce,
            &[0; 32]
        ));
    }
}
