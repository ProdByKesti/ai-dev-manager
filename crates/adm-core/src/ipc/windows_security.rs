//! Fail-closed handle inspection for the discovery object's exact owner-only DACL.
use super::windows_identity::Identity;
use std::{
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr, slice,
};
use windows_sys::Win32::Foundation::{GetHandleInformation, LocalFree, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
};
use windows_sys::Win32::Security::{
    EqualSid, GetAce, GetSecurityDescriptorControl, IsValidAcl, ACL, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PRESENT, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

const OWNER_RIGHTS_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 3, 4, 0, 0, 0];
pub(super) const MAPPING_ACCESS: u32 = 0x0002_0004;
pub(super) const EVENT_ACCESS: u32 = 0x0012_0000;

// Emit only bounded, fixed-schema metadata from the actual failed check. Test
// binaries share a per-process limit; production builds contain no diagnostics.
#[cfg(test)]
fn security_diagnostic(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LINES: AtomicUsize = AtomicUsize::new(0);
    if LINES.fetch_add(1, Ordering::Relaxed) < 32 {
        let _ = writeln!(std::io::stderr().lock(), "WO140 {args}");
    }
}

#[cfg(test)]
macro_rules! security_diagnostic {
    ($($arg:tt)*) => { security_diagnostic(format_args!($($arg)*)) };
}
#[cfg(not(test))]
macro_rules! security_diagnostic {
    ($($arg:tt)*) => {};
}

// Matches PUBLIC_OBJECT_BASIC_INFORMATION in the local Windows SDK winternl.h.
#[repr(C)]
struct ObjectBasicInformation {
    attributes: u32,
    granted_access: u32,
    handle_count: u32,
    pointer_count: u32,
    reserved: [u32; 10],
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryObject(
        handle: *mut std::ffi::c_void,
        class: i32,
        info: *mut std::ffi::c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
}

/// Query the access of this specific handle independently of the object DACL.
fn handle_access(handle: &OwnedHandle, _expected: u32, _stage: &'static str) -> io::Result<u32> {
    let mut flags = 0u32;
    // SAFETY: the handle is live and flags points to writable memory.
    if unsafe { GetHandleInformation(handle.as_raw_handle(), &mut flags) } == 0 {
        security_diagnostic!(
            "stage={_stage} predicate=handle_information query_ok=false expected={_expected:#x}"
        );
        return Err(invalid());
    }
    if flags & HANDLE_FLAG_INHERIT != 0 {
        security_diagnostic!(
            "stage={_stage} predicate=inheritance inherited=true expected={_expected:#x}"
        );
        return Err(invalid());
    }
    let mut info = ObjectBasicInformation {
        attributes: 0,
        granted_access: 0,
        handle_count: 0,
        pointer_count: 0,
        reserved: [0; 10],
    };
    let mut returned = 0u32;
    // SAFETY: buffer matches the SDK structure and remains live through the call.
    let status = unsafe {
        NtQueryObject(
            handle.as_raw_handle(),
            0,
            (&mut info as *mut ObjectBasicInformation).cast(),
            std::mem::size_of::<ObjectBasicInformation>() as u32,
            &mut returned,
        )
    };
    if status < 0 {
        security_diagnostic!("stage={_stage} predicate=native_object_query ntstatus={status:#x} expected={_expected:#x}");
        return Err(invalid());
    }
    Ok(info.granted_access)
}

pub(super) fn verify_handle_at(
    handle: &OwnedHandle,
    expected: u32,
    _stage: &'static str,
) -> io::Result<()> {
    let actual = handle_access(handle, expected, _stage)?;
    if actual != expected {
        security_diagnostic!(
            "stage={_stage} predicate=access_exact expected={expected:#x} actual={actual:#x}"
        );
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn verify_handle(handle: &OwnedHandle, expected: u32) -> io::Result<()> {
    verify_handle_at(handle, expected, "test_handle_exact")
}

pub(super) fn verify_handle_contains(
    handle: &OwnedHandle,
    required: u32,
    _stage: &'static str,
) -> io::Result<()> {
    let actual = handle_access(handle, required, _stage)?;
    if actual & required != required {
        security_diagnostic!(
            "stage={_stage} predicate=access_contains required={required:#x} actual={actual:#x}"
        );
        return Err(invalid());
    }
    Ok(())
}

struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocates the descriptor using LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "unexpected object security",
    )
}

fn expected_ace(bytes: &[u8], expected_access: u32) -> bool {
    const ACE_SIZE: usize = 8 + OWNER_RIGHTS_SID.len();
    if bytes.len() != ACE_SIZE {
        return false;
    }
    let size = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
    let mask = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    bytes[0] == 0
        && bytes[1] == 0
        && size == ACE_SIZE
        && mask == expected_access
        && bytes[8..] == OWNER_RIGHTS_SID
}

/// Verify the existing owner-only pipe policy on the actual connected handle.
/// Descriptor checks do not prove the PID-to-process binding or authentication.
pub(super) fn verify_pipe(handle: &OwnedHandle, identity: &Identity) -> io::Result<()> {
    verify_object(
        handle,
        identity,
        FILE_ALL_ACCESS,
        SE_FILE_OBJECT,
        true,
        "connected_pipe",
    )
}

/// Inspect the actual kernel object, not the descriptor supplied at creation.
/// The logon SID scopes discovery names; actual peer logon authorization is separate.
pub(super) fn verify_at(
    handle: &OwnedHandle,
    identity: &Identity,
    expected_access: u32,
    stage: &'static str,
) -> io::Result<()> {
    verify_object(
        handle,
        identity,
        expected_access,
        SE_KERNEL_OBJECT,
        false,
        stage,
    )
}

#[cfg(test)]
pub(super) fn verify(
    handle: &OwnedHandle,
    identity: &Identity,
    expected_access: u32,
) -> io::Result<()> {
    verify_at(handle, identity, expected_access, "kernel_object")
}

fn verify_object(
    handle: &OwnedHandle,
    identity: &Identity,
    expected_access: u32,
    object_type: SE_OBJECT_TYPE,
    allow_generic_all: bool,
    _object: &'static str,
) -> io::Result<()> {
    #[cfg(test)]
    let object = _object;
    let mut owner = ptr::null_mut();
    let mut acl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: handle is live; all outputs are valid pointers and descriptor is released below.
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            object_type,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        security_diagnostic!("stage={object} predicate=get_security_info status={status}");
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if descriptor.is_null() {
        security_diagnostic!("stage={object} predicate=descriptor_present value=false");
        return Err(invalid());
    }
    let descriptor = Descriptor(descriptor);
    if owner.is_null() || acl.is_null() || identity.user_sid.is_empty() {
        security_diagnostic!("stage={object} predicate=components owner_present={} dacl_pointer_present={} identity_present={}", !owner.is_null(), !acl.is_null(), !identity.user_sid.is_empty());
        return Err(invalid());
    }
    // SAFETY: the descriptor and the validated token SID remain alive throughout.
    if unsafe { EqualSid(owner, identity.user_sid.as_ptr().cast_mut().cast()) } == 0 {
        security_diagnostic!("stage={object} predicate=owner_equal value=false");
        return Err(invalid());
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: descriptor and out parameters are valid.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        security_diagnostic!("stage={object} predicate=descriptor_control_query query_ok=false");
        return Err(invalid());
    }
    if control & (SE_DACL_PRESENT | SE_DACL_PROTECTED) != (SE_DACL_PRESENT | SE_DACL_PROTECTED) {
        security_diagnostic!("stage={object} predicate=dacl_control present={} protected={} expected_mask={:#x} actual={control:#x}", control & SE_DACL_PRESENT != 0, control & SE_DACL_PROTECTED != 0, SE_DACL_PRESENT | SE_DACL_PROTECTED);
        return Err(invalid());
    }
    if unsafe { IsValidAcl(acl) } == 0 {
        security_diagnostic!("stage={object} predicate=acl_valid value=false");
        return Err(invalid());
    }
    // SAFETY: IsValidAcl succeeded and ACL belongs to the retained descriptor.
    let header = unsafe { &*acl };
    if header.AceCount != 1 {
        security_diagnostic!(
            "stage={object} predicate=ace_count expected=1 actual={}",
            header.AceCount
        );
        return Err(invalid());
    }
    let mut ace = ptr::null_mut();
    // SAFETY: the checked ACL has exactly one ACE and output pointer is valid.
    if unsafe { GetAce(acl, 0, &mut ace) } == 0 {
        security_diagnostic!("stage={object} predicate=get_ace query_ok=false");
        return Err(invalid());
    }
    if ace.is_null() {
        security_diagnostic!("stage={object} predicate=ace_present value=false");
        return Err(invalid());
    }
    let start = acl as usize;
    let end = start.checked_add(header.AclSize as usize).ok_or_else(|| {
        security_diagnostic!("stage={object} predicate=acl_bounds_overflow");
        invalid()
    })?;
    let address = ace as usize;
    const ACE_SIZE: usize = 8 + OWNER_RIGHTS_SID.len();
    if address < start
        || address
            .checked_add(ACE_SIZE)
            .filter(|v| *v <= end)
            .is_none()
    {
        security_diagnostic!("stage={object} predicate=ace_bounds valid=false");
        return Err(invalid());
    }
    // SAFETY: the complete fixed-size ACE was bounded inside the validated ACL.
    let bytes = unsafe { slice::from_raw_parts(ace.cast::<u8>(), ACE_SIZE) };
    if !expected_ace(bytes, expected_access)
        && !(allow_generic_all && expected_ace(bytes, 0x1000_0000))
    {
        #[cfg(test)]
        security_diagnostic!("stage={object} predicate=ace_fields expected_type=0 actual_type={} expected_flags=0 actual_flags={} expected_size={} actual_size={} expected_mask={expected_access:#x} allow_generic_all={allow_generic_all} actual_mask={:#x} sid_equal_owner_rights={}", bytes[0], bytes[1], ACE_SIZE, u16::from_le_bytes([bytes[2], bytes[3]]), u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]), bytes[8..] == OWNER_RIGHTS_SID);
        return Err(invalid());
    }
    Ok(())
}

/// Bounded, test-only inspection; never changes the verification result.
#[cfg(test)]
pub(super) fn diagnose(
    handle: &OwnedHandle,
    identity: &Identity,
    ace_access: u32,
    handle_access: u32,
    label: &str,
) {
    let mut flags = 0;
    let flag_ok = unsafe { GetHandleInformation(handle.as_raw_handle(), &mut flags) } != 0;
    let mut info = ObjectBasicInformation {
        attributes: 0,
        granted_access: 0,
        handle_count: 0,
        pointer_count: 0,
        reserved: [0; 10],
    };
    let mut returned = 0;
    let nt = unsafe {
        NtQueryObject(
            handle.as_raw_handle(),
            0,
            (&mut info as *mut ObjectBasicInformation).cast(),
            std::mem::size_of::<ObjectBasicInformation>() as u32,
            &mut returned,
        )
    };
    let mut owner = ptr::null_mut();
    let mut acl: *mut ACL = ptr::null_mut();
    let mut raw = ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut raw,
        )
    };
    eprintln!("WO112 {label} handle flags_ok={flag_ok} flags={flags:#x} ntstatus={nt:#x} expected_access={handle_access:#x} actual_access={:#x} security_status={status}", info.granted_access);
    if status != 0 || raw.is_null() {
        eprintln!("WO112 {label} stage=security_query_or_descriptor");
        return;
    }
    let descriptor = Descriptor(raw);
    let owner_equal = !owner.is_null()
        && !identity.user_sid.is_empty()
        && unsafe { EqualSid(owner, identity.user_sid.as_ptr().cast_mut().cast()) } != 0;
    let mut control = 0u16;
    let mut revision = 0u32;
    let control_ok =
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } != 0;
    let valid_acl = !acl.is_null() && unsafe { IsValidAcl(acl) } != 0;
    let expected_control = SE_DACL_PRESENT | SE_DACL_PROTECTED;
    eprintln!("WO112 {label} owner_equal={owner_equal} control_ok={control_ok} expected_control_mask={expected_control:#x} actual_control={control:#x} acl_valid={valid_acl}");
    if !valid_acl {
        eprintln!("WO112 {label} stage=acl_unavailable");
        return;
    }
    let header = unsafe { &*acl };
    eprintln!("WO112 {label} expected_ace_count=1 actual_ace_count={} expected_type=0 expected_flags=0 expected_mask={ace_access:#x} expected_sid=owner_rights", header.AceCount);
    let mut ace = ptr::null_mut();
    let start = acl as usize;
    let end = start.checked_add(header.AclSize as usize);
    if header.AceCount == 0
        || unsafe { GetAce(acl, 0, &mut ace) } == 0
        || ace.is_null()
        || end.is_none()
    {
        eprintln!("WO112 {label} stage=ace_unavailable");
        return;
    }
    let address = ace as usize;
    if address < start
        || address
            .checked_add(20)
            .filter(|v| *v <= end.unwrap())
            .is_none()
    {
        eprintln!("WO112 {label} stage=ace_out_of_bounds");
        return;
    }
    let bytes = unsafe { slice::from_raw_parts(ace.cast::<u8>(), 20) };
    let mask = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let size = u16::from_le_bytes([bytes[2], bytes[3]]);
    eprintln!("WO112 {label} actual_type={} actual_flags={} actual_size={size} actual_mask={mask:#x} sid_equal_owner_rights={}", bytes[0], bytes[1], bytes[8..] == OWNER_RIGHTS_SID);
    let stage = if owner.is_null() || acl.is_null() || identity.user_sid.is_empty() {
        "missing_identity_or_descriptor_part"
    } else if !owner_equal {
        "owner_mismatch"
    } else if !control_ok || control & expected_control != expected_control {
        "descriptor_control"
    } else if !valid_acl {
        "invalid_acl"
    } else if header.AceCount != 1 {
        "ace_count"
    } else if !expected_ace(bytes, ace_access) {
        "ace_fields"
    } else if !flag_ok || flags & HANDLE_FLAG_INHERIT != 0 {
        "handle_flags"
    } else if nt < 0 || info.granted_access != handle_access {
        "handle_access"
    } else {
        "none"
    };
    eprintln!("WO112 {label} stage={stage}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_owner_ace_rejects_generic_extra_and_unexpected_fields() {
        for mask in [MAPPING_ACCESS, EVENT_ACCESS] {
            let mut ace = [0u8; 20];
            ace[2..4].copy_from_slice(&20u16.to_le_bytes());
            ace[4..8].copy_from_slice(&mask.to_le_bytes());
            ace[8..].copy_from_slice(&OWNER_RIGHTS_SID);
            assert!(expected_ace(&ace, mask));
            for added in [0x1000_0000u32, 0x0004_0000, 0x0008_0000, 2] {
                let mut bad = ace;
                bad[4..8].copy_from_slice(&(mask | added).to_le_bytes());
                assert!(!expected_ace(&bad, mask));
            }
            for index in [0usize, 1, 2, 8] {
                let mut bad = ace;
                bad[index] ^= 1;
                assert!(!expected_ace(&bad, mask));
            }
            assert!(!expected_ace(&ace[..19], mask));
        }
    }

    #[test]
    fn pipe_owner_ace_accepts_only_the_existing_full_access_forms() {
        for mask in [FILE_ALL_ACCESS, 0x1000_0000u32] {
            let mut ace = [0u8; 20];
            ace[2..4].copy_from_slice(&20u16.to_le_bytes());
            ace[4..8].copy_from_slice(&mask.to_le_bytes());
            ace[8..].copy_from_slice(&OWNER_RIGHTS_SID);
            assert!(expected_ace(&ace, mask));
            ace[1] = 0x10;
            assert!(!expected_ace(&ace, mask));
        }
    }
}
