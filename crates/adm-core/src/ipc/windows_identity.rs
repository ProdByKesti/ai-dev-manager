//! Current process token identity only; no registry authorization is implied.
use std::{
    io, mem,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr, slice,
};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::Security::{
    GetTokenInformation, IsValidSid, SecurityIdentification, TokenImpersonation,
    TokenImpersonationLevel, TokenLogonSid, TokenPrimary, TokenType, TokenUser, TOKEN_GROUPS,
    TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const MAX_TOKEN_INFO: usize = 1024 * 1024;
const MAX_SID: usize = 68; // SID header plus at most 15 subauthorities
const LOGON_ID: u32 = 0xc000_0000;
const GROUP_ENABLED: u32 = 0x4;
const GROUP_DENY_ONLY: u32 = 0x10;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "identity unavailable")
}

/// Binary SIDs copied from the OS token, not caller-provided strings.
pub(super) struct Identity {
    pub(super) user_sid: Vec<u8>,
    pub(super) logon_sid: Vec<u8>,
}

struct TokenInfo {
    words: Vec<usize>,
    len: usize,
}

impl TokenInfo {
    fn query(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Self> {
        let mut required = 0u32;
        // SAFETY: Probe passes no output buffer and a valid length pointer.
        let probe = unsafe {
            GetTokenInformation(
                token.as_raw_handle() as HANDLE,
                class,
                ptr::null_mut(),
                0,
                &mut required,
            )
        };
        let error = unsafe { GetLastError() };
        if probe != 0
            || error != ERROR_INSUFFICIENT_BUFFER
            || required == 0
            || required as usize > MAX_TOKEN_INFO
        {
            return Err(invalid());
        }
        let mut words = vec![0usize; (required as usize).div_ceil(mem::size_of::<usize>())];
        let mut returned = 0u32;
        // SAFETY: buffer is aligned, writable and at least required bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle() as HANDLE,
                class,
                words.as_mut_ptr().cast(),
                required,
                &mut returned,
            )
        };
        if ok == 0 || returned == 0 || returned > required {
            return Err(invalid());
        }
        Ok(Self {
            words,
            len: returned as usize,
        })
    }

    fn copy_sid(&self, sid: *mut std::ffi::c_void) -> io::Result<Vec<u8>> {
        let start = self.words.as_ptr() as usize;
        let end = start.checked_add(self.len).ok_or_else(invalid)?;
        let address = sid as usize;
        if address < start || address.checked_add(8).filter(|v| *v <= end).is_none() {
            return Err(invalid());
        }
        // SAFETY: eight-byte SID header was checked against the token buffer.
        let header = unsafe { slice::from_raw_parts(sid.cast::<u8>(), 8) };
        let size = 8usize + usize::from(header[1]) * 4;
        if size > MAX_SID || address.checked_add(size).filter(|v| *v <= end).is_none() {
            return Err(invalid());
        }
        // SAFETY: whole SID is within the live buffer before the OS validates it.
        if unsafe { IsValidSid(sid) } == 0 {
            return Err(invalid());
        }
        Ok(unsafe { slice::from_raw_parts(sid.cast::<u8>(), size) }.to_vec())
    }

    fn integer(&self) -> io::Result<i32> {
        if self.len != mem::size_of::<i32>() {
            return Err(invalid());
        }
        // SAFETY: token buffer is aligned and contains exactly one i32.
        Ok(unsafe { *(self.words.as_ptr() as *const i32) })
    }
}

impl Identity {
    pub(super) fn current() -> io::Result<Self> {
        let mut raw: HANDLE = ptr::null_mut();
        // SAFETY: current process pseudo-handle and output pointer are valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0
            || raw.is_null()
        {
            return Err(invalid());
        }
        // SAFETY: successful OpenProcessToken returns an owned real handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        Self::from_primary_token(&token)
    }

    /// Validate the OS token, not a caller-declared SID or session identifier.
    pub(super) fn from_primary_token(token: &OwnedHandle) -> io::Result<Self> {
        if TokenInfo::query(token, TokenType)?.integer()? != TokenPrimary {
            return Err(invalid());
        }
        Self::from_checked_token(token)
    }

    /// Validate an actual thread token before inspecting its user and logon SIDs.
    pub(super) fn from_identification_token(token: &OwnedHandle) -> io::Result<Self> {
        let token_type = TokenInfo::query(token, TokenType)?.integer()?;
        let level = TokenInfo::query(token, TokenImpersonationLevel)?.integer()?;
        if !valid_client_token_shape(token_type, level) {
            return Err(invalid());
        }
        Self::from_checked_token(token)
    }

    fn from_checked_token(token: &OwnedHandle) -> io::Result<Self> {
        let user = TokenInfo::query(token, TokenUser)?;
        if user.len < mem::size_of::<TOKEN_USER>() {
            return Err(invalid());
        }
        // SAFETY: aligned token buffer contains at least a TOKEN_USER.
        let user_sid =
            user.copy_sid(unsafe { (*(user.words.as_ptr() as *const TOKEN_USER)).User.Sid })?;
        let logon = TokenInfo::query(token, TokenLogonSid)?;
        if logon.len < mem::size_of::<TOKEN_GROUPS>() {
            return Err(invalid());
        }
        // SAFETY: aligned token buffer contains a TOKEN_GROUPS with one entry.
        let groups = unsafe { &*(logon.words.as_ptr() as *const TOKEN_GROUPS) };
        if groups.GroupCount != 1 || !valid_logon_attributes(groups.Groups[0].Attributes) {
            return Err(invalid());
        }
        let logon_sid = logon.copy_sid(groups.Groups[0].Sid)?;
        Ok(Self {
            user_sid,
            logon_sid,
        })
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.user_sid == other.user_sid && self.logon_sid == other.logon_sid
    }
}

fn valid_client_token_shape(token_type: i32, level: i32) -> bool {
    token_type == TokenImpersonation && level == SecurityIdentification
}

fn valid_logon_attributes(attributes: u32) -> bool {
    attributes & LOGON_ID == LOGON_ID
        && attributes & GROUP_ENABLED != 0
        && attributes & GROUP_DENY_ONLY == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_identity_has_bounded_valid_distinct_sid_types() {
        let id = Identity::current().unwrap();
        assert!((8..=MAX_SID).contains(&id.user_sid.len()));
        assert!((8..=MAX_SID).contains(&id.logon_sid.len()));
        assert_ne!(id.user_sid, id.logon_sid);
    }

    #[test]
    fn token_buffer_rejects_out_of_bounds_sid() {
        let buffer = TokenInfo {
            words: vec![0usize; 4],
            len: 4 * mem::size_of::<usize>(),
        };
        assert!(buffer.copy_sid(ptr::null_mut()).is_err());
        let end = (buffer.words.as_ptr() as usize + buffer.len) as *mut std::ffi::c_void;
        assert!(buffer.copy_sid(end).is_err());
    }

    #[test]
    fn logon_attributes_reject_disabled_deny_only_or_missing_logon_id() {
        assert!(valid_logon_attributes(LOGON_ID | GROUP_ENABLED));
        assert!(!valid_logon_attributes(LOGON_ID));
        assert!(!valid_logon_attributes(GROUP_ENABLED));
        assert!(!valid_logon_attributes(
            LOGON_ID | GROUP_ENABLED | GROUP_DENY_ONLY
        ));
    }

    #[test]
    fn identity_comparison_requires_both_user_and_logon() {
        let expected = Identity {
            user_sid: vec![1],
            logon_sid: vec![2],
        };
        assert!(expected.matches(&Identity {
            user_sid: vec![1],
            logon_sid: vec![2]
        }));
        assert!(!expected.matches(&Identity {
            user_sid: vec![3],
            logon_sid: vec![2]
        }));
        assert!(!expected.matches(&Identity {
            user_sid: vec![1],
            logon_sid: vec![3]
        }));
    }

    #[test]
    fn malformed_token_scalar_is_rejected() {
        let short = TokenInfo {
            words: vec![0],
            len: 1,
        };
        assert!(short.integer().is_err());
    }

    #[test]
    fn rejects_wrong_token_type_or_impersonation_level() {
        assert!(valid_client_token_shape(
            TokenImpersonation,
            SecurityIdentification
        ));
        assert!(!valid_client_token_shape(
            TokenPrimary,
            SecurityIdentification
        ));
        assert!(!valid_client_token_shape(TokenImpersonation, 0));
        assert!(!valid_client_token_shape(TokenImpersonation, 2));
        assert!(!valid_client_token_shape(TokenImpersonation, 3));
    }
}
