//! Per-start cryptographic material. Creation alone conveys no OS ownership.
use std::{io, ptr};

pub(super) struct Generation {
    pub(super) generation: [u8; 32],
    pub(super) session: [u8; 32],
    pub(super) endpoint: [u8; 32],
    key: [u8; 32],
}

impl Generation {
    pub(super) fn new() -> io::Result<Self> {
        // Initialize the guard before filling the key so all failure paths scrub it.
        let mut result = Self {
            generation: [0; 32],
            session: [0; 32],
            endpoint: [0; 32],
            key: [0; 32],
        };
        for field in [
            &mut result.generation,
            &mut result.session,
            &mut result.endpoint,
            &mut result.key,
        ] {
            getrandom::fill(field).map_err(|_| io::Error::other("random generation failed"))?;
            if *field == [0; 32] {
                return Err(io::Error::other("invalid random value"));
            }
        }
        Ok(result)
    }

    pub(super) fn key(&self) -> &[u8; 32] {
        &self.key
    }

    /// Prepare the exact frame and HMAC binding for this generation. This does
    /// not publish it or establish ownership of a listener or database lock.
    #[cfg(windows)]
    pub(super) fn prepare_record(&self) -> io::Result<(Vec<u8>, super::handshake::Binding)> {
        let protected = super::windows_dpapi::protect(self.key(), &self.session)?;
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid rendezvous record");
        let record = super::rendezvous::Record::active(
            self.generation,
            self.session,
            self.endpoint,
            protected,
        )
        .ok_or_else(invalid)?;
        let bytes = record.encode().ok_or_else(invalid)?;
        let decoded =
            super::rendezvous::Record::decode_canonical_active(&bytes).ok_or_else(invalid)?;
        let binding = super::handshake::Binding::from_record(&decoded);
        let frame = super::shared_frame::encode(&bytes).ok_or_else(invalid)?;
        Ok((frame, binding))
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        for byte in &mut self.key {
            // SAFETY: each byte belongs exclusively to this guard.
            unsafe { ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_generations_have_fresh_nonzero_material() {
        let first = Generation::new().unwrap();
        let second = Generation::new().unwrap();
        assert_ne!(first.generation, [0; 32]);
        assert_ne!(first.session, [0; 32]);
        assert_ne!(first.endpoint, [0; 32]);
        assert_ne!(*first.key(), [0; 32]);
        assert_ne!(first.generation, second.generation);
        assert_ne!(first.session, second.session);
        assert_ne!(first.endpoint, second.endpoint);
        assert_ne!(first.key(), second.key());
    }

    #[cfg(windows)]
    #[test]
    fn generated_record_protects_key_for_its_own_session() {
        let generation = Generation::new().unwrap();
        let (frame, _) = generation.prepare_record().unwrap();
        assert!(super::super::shared_frame::decode(&frame).is_some());
        let record = super::super::shared_frame::decode_canonical_active(&frame).unwrap();
        assert_eq!(
            super::super::windows_dpapi::unprotect(&record.protected_key, &record.session).unwrap(),
            *generation.key()
        );
        assert!(super::super::windows_dpapi::unprotect(&record.protected_key, &[0; 32]).is_err());
    }
}
