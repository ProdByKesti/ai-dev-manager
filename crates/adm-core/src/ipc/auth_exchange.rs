//! Typed cryptographic exchange only. Completion grants no OS identity or
//! application authorization; callers must enforce those separately.
use super::{
    handshake::{self, Binding},
    proof, verify_proof, Role, Transcript, AUTH_TIMEOUT_SECS,
};
use sha2::{Digest, Sha256};
use std::{
    io,
    time::{Duration, Instant},
};

const HELLO: u8 = 1;
const CHALLENGE: u8 = 2;
const CLIENT_PROOF: u8 = 3;
const FINISH: u8 = 4;

fn deadline_check(deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "authentication deadline",
        ));
    }
    if remaining > Duration::from_secs(AUTH_TIMEOUT_SECS) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "authentication deadline too long",
        ));
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid authentication frame")
}

fn field(frame: &[u8], kind: u8, size: usize) -> io::Result<&[u8]> {
    if frame.len() != size + 1 || frame[0] != kind {
        return Err(invalid());
    }
    Ok(&frame[1..])
}

/// Local MAC checks only; server delivery of the finish is checked separately.
/// This value must never be treated as an authorized session.
pub(super) struct CryptoComplete {
    // The verified finish tag is already transmitted during authentication.
    // Fresh transcript nonces bind completion to this exchange without keeping the key.
    finish_tag: [u8; 32],
}

impl CryptoComplete {
    fn completion_frame(&self, domain: &[u8], request: &[u8], response: &[u8]) -> Vec<u8> {
        let mut digest = Sha256::new();
        digest.update(domain);
        digest.update(self.finish_tag);
        digest.update((request.len() as u32).to_be_bytes());
        digest.update(request);
        digest.update((response.len() as u32).to_be_bytes());
        digest.update(response);
        let mut frame = Vec::with_capacity(33);
        frame.push(if domain == b"ADM-IPC-COMPLETE-v1" {
            5
        } else {
            6
        });
        frame.extend_from_slice(&digest.finalize());
        frame
    }

    pub(super) fn completion(&self, request: &[u8], response: &[u8]) -> Vec<u8> {
        self.completion_frame(b"ADM-IPC-COMPLETE-v1", request, response)
    }

    pub(super) fn completion_ack(&self, request: &[u8], response: &[u8]) -> Vec<u8> {
        self.completion_frame(b"ADM-IPC-COMPLETE-ACK-v1", request, response)
    }
}

pub(super) struct ClientAwaitServer<'a> {
    key: &'a [u8; 32],
    binding: Binding,
    client_nonce: [u8; 32],
    deadline: Instant,
}
pub(super) struct ClientAwaitFinish<'a> {
    key: &'a [u8; 32],
    transcript: Transcript,
    deadline: Instant,
}
pub(super) struct ServerAwaitClient<'a> {
    key: &'a [u8; 32],
    transcript: Transcript,
    deadline: Instant,
}

impl<'a> ClientAwaitServer<'a> {
    pub(super) fn start(
        key: &'a [u8; 32],
        binding: Binding,
        deadline: Instant,
    ) -> io::Result<(Vec<u8>, Self)> {
        deadline_check(deadline)?;
        let client_nonce = handshake::fresh_nonce()?;
        deadline_check(deadline)?;
        let mut frame = vec![HELLO];
        frame.extend_from_slice(&client_nonce);
        Ok((
            frame,
            Self {
                key,
                binding,
                client_nonce,
                deadline,
            },
        ))
    }

    pub(super) fn receive(self, frame: &[u8]) -> io::Result<(Vec<u8>, ClientAwaitFinish<'a>)> {
        deadline_check(self.deadline)?;
        let body = field(frame, CHALLENGE, 64)?;
        let server_nonce: [u8; 32] = body[..32].try_into().map_err(|_| invalid())?;
        let tag = handshake::client_proof(
            self.key,
            self.binding,
            self.client_nonce,
            server_nonce,
            &body[32..],
        )
        .ok_or_else(invalid)?;
        let transcript = self
            .binding
            .transcript(self.client_nonce, server_nonce)
            .ok_or_else(invalid)?;
        deadline_check(self.deadline)?;
        let mut response = vec![CLIENT_PROOF];
        response.extend_from_slice(&tag);
        Ok((
            response,
            ClientAwaitFinish {
                key: self.key,
                transcript,
                deadline: self.deadline,
            },
        ))
    }
}

impl ClientAwaitFinish<'_> {
    pub(super) fn receive(self, frame: &[u8]) -> io::Result<CryptoComplete> {
        deadline_check(self.deadline)?;
        let tag = field(frame, FINISH, 32)?;
        if !verify_proof(self.key, Role::ServerFinish, &self.transcript, tag) {
            return Err(invalid());
        }
        deadline_check(self.deadline)?;
        let finish_tag: [u8; 32] = tag.try_into().map_err(|_| invalid())?;
        Ok(CryptoComplete { finish_tag })
    }
}

impl<'a> ServerAwaitClient<'a> {
    /// No peer-identity assertion is made here; use only with the real verified connection.
    pub(super) fn start(
        key: &'a [u8; 32],
        binding: Binding,
        frame: &[u8],
        deadline: Instant,
    ) -> io::Result<(Vec<u8>, Self)> {
        deadline_check(deadline)?;
        let client_nonce: [u8; 32] = field(frame, HELLO, 32)?.try_into().map_err(|_| invalid())?;
        let server_nonce = handshake::fresh_nonce()?;
        let transcript = binding
            .transcript(client_nonce, server_nonce)
            .ok_or_else(invalid)?;
        let tag = proof(key, Role::Server, &transcript);
        deadline_check(deadline)?;
        let mut response = vec![CHALLENGE];
        response.extend_from_slice(&server_nonce);
        response.extend_from_slice(&tag);
        Ok((
            response,
            Self {
                key,
                transcript,
                deadline,
            },
        ))
    }

    pub(super) fn receive(self, frame: &[u8]) -> io::Result<(Vec<u8>, CryptoComplete)> {
        deadline_check(self.deadline)?;
        let tag = field(frame, CLIENT_PROOF, 32)?;
        if !verify_proof(self.key, Role::Client, &self.transcript, tag) {
            return Err(invalid());
        }
        let finish = proof(self.key, Role::ServerFinish, &self.transcript);
        deadline_check(self.deadline)?;
        let mut response = vec![FINISH];
        response.extend_from_slice(&finish);
        Ok((response, CryptoComplete { finish_tag: finish }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::rendezvous::Record;

    fn binding(value: u8) -> Binding {
        let bytes = Record::active([value; 32], [2; 32], [3; 32], vec![4; 64])
            .unwrap()
            .encode()
            .unwrap();
        Binding::from_record(&Record::decode_canonical_active(&bytes).unwrap())
    }

    #[test]
    fn typed_exchange_validates_both_proofs_and_finish() {
        let key = [7; 32];
        let deadline = Instant::now() + Duration::from_secs(3);
        let (hello, client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (challenge, server) =
            ServerAwaitClient::start(&key, binding(1), &hello, deadline).unwrap();
        let (proof, client) = client.receive(&challenge).unwrap();
        let (finish, server_complete) = server.receive(&proof).unwrap();
        let client_result = client.receive(&finish);
        assert!(client_result.is_ok());
        let client_complete = client_result.unwrap();
        let request = b"typed request";
        let response = b"typed response";
        assert_eq!(
            client_complete.completion(request, response),
            server_complete.completion(request, response)
        );
        assert_eq!(
            client_complete.completion_ack(request, response),
            server_complete.completion_ack(request, response)
        );
        assert_ne!(
            client_complete.completion(request, response),
            client_complete.completion_ack(request, response)
        );
        assert_ne!(
            client_complete.completion(request, response),
            client_complete.completion(b"other request", response)
        );
        assert_ne!(
            client_complete.completion(request, response),
            client_complete.completion(request, b"other response")
        );
    }

    #[test]
    fn rejects_wrong_generation_replay_role_and_bad_lengths() {
        let key = [7; 32];
        let deadline = Instant::now() + Duration::from_secs(3);
        let (hello, client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (challenge, _) = ServerAwaitClient::start(&key, binding(9), &hello, deadline).unwrap();
        assert!(client.receive(&challenge).is_err());
        let (old_hello, _) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (old_challenge, _) =
            ServerAwaitClient::start(&key, binding(1), &old_hello, deadline).unwrap();
        let (_, new_client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        assert!(new_client.receive(&old_challenge).is_err());
        for bad in [&[][..], &[HELLO][..], &[CLIENT_PROOF; 33][..]] {
            assert!(ServerAwaitClient::start(&key, binding(1), bad, deadline).is_err());
        }
    }

    #[test]
    fn rejects_reflected_or_modified_proof_and_forged_finish() {
        let key = [7; 32];
        let deadline = Instant::now() + Duration::from_secs(3);
        let (hello, client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (challenge, server) =
            ServerAwaitClient::start(&key, binding(1), &hello, deadline).unwrap();
        let (mut client_proof, client) = client.receive(&challenge).unwrap();
        client_proof[1] ^= 1;
        assert!(server.receive(&client_proof).is_err());
        let mut reflected = vec![FINISH];
        reflected.extend_from_slice(&challenge[33..]);
        assert!(client.receive(&reflected).is_err());
    }

    #[test]
    fn rejects_stale_finish_and_expired_exchange() {
        let key = [7; 32];
        let deadline = Instant::now() + Duration::from_secs(3);
        let (hello, client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (challenge, server) =
            ServerAwaitClient::start(&key, binding(1), &hello, deadline).unwrap();
        let (proof, _) = client.receive(&challenge).unwrap();
        let (old_finish, _) = server.receive(&proof).unwrap();
        let (hello, client) = ClientAwaitServer::start(&key, binding(1), deadline).unwrap();
        let (challenge, _) = ServerAwaitClient::start(&key, binding(1), &hello, deadline).unwrap();
        let (_, client) = client.receive(&challenge).unwrap();
        assert!(client.receive(&old_finish).is_err());
        assert!(ClientAwaitServer::start(&key, binding(1), Instant::now()).is_err());
    }
}
