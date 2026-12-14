//! Incomplete, private registry primitives. No key-opening or publication API.
//!
//! Do not connect this module to the core until object, owner, DACL, logon
//! session and exclusive ownership are verified on a trusted registry handle.
use std::{io, ptr};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegQueryValueExW, HKEY, REG_BINARY, REG_VALUE_TYPE,
};
use super::rendezvous::{Record, MAX_RECORD_BYTES};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "registry record unavailable")
}

/// Owns an actual open registry handle, never a predefined root handle.
/// Intentionally has no constructor until handle verification is implemented.
struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: the sole owner holds a real HKEY that must be closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn validate_value(kind: REG_VALUE_TYPE, bytes: &[u8]) -> io::Result<Record> {
    if kind != REG_BINARY || bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    Record::decode(bytes).ok_or_else(invalid)
}

impl RegistryKey {
    /// The caller must already have verified the handle and session identity.
    /// Not reachable in production: no constructor is provided.
    fn read_record(&self) -> io::Result<Record> {
        let name: Vec<u16> = "rendezvous".encode_utf16().chain([0]).collect();
        let mut bytes = vec![0u8; MAX_RECORD_BYTES];
        let mut len = MAX_RECORD_BYTES as u32;
        let mut kind = 0;
        // SAFETY: the key is an owned open handle; name and output buffer remain
        // valid through the call. A changing or oversized value fails closed.
        let status = unsafe { RegQueryValueExW(self.0, name.as_ptr(), ptr::null(),
            &mut kind, bytes.as_mut_ptr(), &mut len) };
        if status != ERROR_SUCCESS || len as usize > bytes.len() { return Err(invalid()); }
        validate_value(kind, &bytes[..len as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::REG_SZ;

    #[test]
    fn binary_value_accepts_valid_synthetic_record() {
        let value = serde_json::json!({
            "version": 1,
            "generation": vec![1; 32],
            "session": vec![2; 32],
            "endpoint": vec![3; 32],
            "state": {"state": "inactive"}
        });
        let encoded = serde_json::to_vec(&value).unwrap();
        assert!(validate_value(REG_BINARY, &encoded).is_ok());
        assert!(validate_value(REG_SZ, &encoded).is_err());
    }

    #[test]
    fn invalid_type_size_and_payload_are_rejected() {
        assert!(validate_value(REG_SZ, b"synthetic").is_err());
        assert!(validate_value(REG_BINARY, b"").is_err());
        assert!(validate_value(REG_BINARY, &vec![0; MAX_RECORD_BYTES + 1]).is_err());
        assert!(validate_value(REG_BINARY, br#"{"version":1}"#).is_err());
        assert_eq!(validate_value(REG_BINARY, b"secret sentinel").err().unwrap().to_string(),
            "registry record unavailable");
    }
}

#[cfg(test)]
mod additional_record_tests {
    use super::*;

    #[test]
    fn rejects_unknown_record_fields() {
        let value = serde_json::json!({
            "version": 1,
            "generation": vec![1; 32],
            "session": vec![2; 32],
            "endpoint": vec![3; 32],
            "state": {"state": "inactive"},
            "unexpected": true
        });
        let encoded = serde_json::to_vec(&value).unwrap();
        assert!(validate_value(REG_BINARY, &encoded).is_err());
    }
}
