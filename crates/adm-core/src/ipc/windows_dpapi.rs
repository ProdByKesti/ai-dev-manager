//! DPAPI primitives only: no registry access, peer identity, or ownership proof.
use std::{io, ptr, slice};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

const KEY_BYTES: usize = 32;
const MAX_PROTECTED: usize = 4096;

fn failure() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "DPAPI operation failed")
}

// DPAPI allocates outputs with LocalAlloc. Scrub output before freeing, including
// decrypted material, even when the caller rejects its length.
struct Output(CRYPT_INTEGER_BLOB);

impl Drop for Output {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            for i in 0..self.0.cbData as usize {
                // SAFETY: DPAPI returned cbData bytes at pbData; this allocation
                // is exclusively held here until LocalFree.
                unsafe { ptr::write_volatile(self.0.pbData.add(i), 0) };
            }
            // SAFETY: DPAPI output is LocalAlloc-owned and is freed once.
            unsafe { LocalFree(self.0.pbData.cast()) };
        }
    }
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Protect a 256-bit key with the current user profile and session entropy.
pub(super) fn protect(key: &[u8; KEY_BYTES], session: &[u8; 32]) -> io::Result<Vec<u8>> {
    if *session == [0; 32] {
        return Err(failure());
    }
    let input = blob(key);
    let entropy = blob(session);
    let mut output = Output(CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    });
    // SAFETY: Inputs remain valid for the duration of the call, and output is
    // initialized and released by Output. No machine scope or UI is requested.
    let ok = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            &entropy,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        )
    };
    if ok == 0
        || output.0.pbData.is_null()
        || output.0.cbData == 0
        || output.0.cbData as usize > MAX_PROTECTED
    {
        return Err(failure());
    }
    // SAFETY: Successful DPAPI call returned cbData readable bytes.
    Ok(unsafe { slice::from_raw_parts(output.0.pbData, output.0.cbData as usize) }.to_vec())
}

/// Recover a key only for matching session entropy; returned bytes are secret.
pub(super) fn unprotect(protected: &[u8], session: &[u8; 32]) -> io::Result<[u8; KEY_BYTES]> {
    if protected.is_empty() || protected.len() > MAX_PROTECTED || *session == [0; 32] {
        return Err(failure());
    }
    let input = blob(protected);
    let entropy = blob(session);
    let mut output = Output(CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    });
    // SAFETY: Inputs and out pointer are valid; no description is requested.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            &entropy,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        )
    };
    if ok == 0 || output.0.pbData.is_null() || output.0.cbData as usize != KEY_BYTES {
        return Err(failure());
    }
    let mut key = [0u8; KEY_BYTES];
    // SAFETY: The successful output length was checked before copying.
    key.copy_from_slice(unsafe { slice::from_raw_parts(output.0.pbData, KEY_BYTES) });
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_synthetic_key_and_matching_session() {
        let key = [42; KEY_BYTES];
        let session = [7; 32];
        let protected = protect(&key, &session).unwrap();
        assert_eq!(unprotect(&protected, &session).unwrap(), key);
        assert!(unprotect(&protected, &[8; 32]).is_err());
    }

    #[test]
    fn rejects_corrupt_and_invalid_inputs() {
        let session = [7; 32];
        let mut protected = protect(&[42; KEY_BYTES], &session).unwrap();
        let i = protected.len() / 2;
        protected[i] ^= 0x80;
        assert!(unprotect(&protected, &session).is_err());
        assert!(unprotect(&[], &session).is_err());
        assert!(unprotect(&vec![0; MAX_PROTECTED + 1], &session).is_err());
        assert!(protect(&[42; KEY_BYTES], &[0; 32]).is_err());
    }
}
