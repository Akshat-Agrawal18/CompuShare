//! Windows access control for secret files.
//!
//! Unix gets `0600` from `open(2)`; Windows has no mode bits, and a new file
//! inherits the ACL of its directory, which may grant other accounts access.
//! So on Windows:
//!
//! - [`create_new_private`] creates the file with an explicit, protected DACL
//!   (no inherited entries) that grants full control to the current user and
//!   to `SYSTEM` only. The DACL is part of the `CreateFileW` call, so there is
//!   no moment at which the file exists with a broader ACL.
//! - [`check_private`] refuses a file whose DACL is missing (a NULL DACL
//!   grants everyone full access) or that allows read, write or ownership
//!   changes to anyone except the current user, `SYSTEM` and
//!   `BUILTIN\Administrators`. That rejects `Everyone`, `Users`,
//!   `Authenticated Users` and any other account or group. Administrators
//!   are accepted because profile directories grant them access by default
//!   and an administrator can take ownership of any file anyway.
//!
//! # Why this module uses `unsafe`
//!
//! The workspace denies `unsafe_code`. Neither the standard library nor a
//! maintained safe crate exposes security descriptors (`windows-acl` and
//! `windows-permissions` are unmaintained), so this module calls the Win32
//! API through `windows-sys`. The `unsafe` is confined to this file; every
//! block states the invariant it relies on. Memory returned by the system
//! (`LocalAlloc`-owned descriptors and strings) is freed by [`LocalBox`], and
//! SIDs are copied into owned, aligned buffers before use.
#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CopySid, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
    GetTokenInformation, INHERIT_ONLY_ACE, IsValidSid, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::IdentityError;

// ACE types (winnt.h). Defined here to avoid pulling in the large
// `Win32_System_SystemServices` feature for four constants.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x0;
const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 0x5;
const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 0x9;
const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 0xB;

/// Access bits that matter for a secret: reading or changing its contents,
/// deleting it, or changing who may do so. Allow entries that grant only
/// other bits (`SYNCHRONIZE`, `READ_CONTROL`, attribute reads) are harmless.
const SENSITIVE_ACCESS: u32 = 0x0000_0001 // FILE_READ_DATA
    | 0x0000_0002 // FILE_WRITE_DATA
    | 0x0000_0004 // FILE_APPEND_DATA
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000 // GENERIC_WRITE
    | 0x8000_0000; // GENERIC_READ

/// A buffer allocated by the system with `LocalAlloc`, freed on drop.
struct LocalBox(*mut core::ffi::c_void);

impl Drop for LocalBox {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate it
            // with LocalAlloc and is freed exactly once, here.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// An owned SID in an 8-byte-aligned buffer (SIDs contain `u32` fields).
struct Sid {
    buf: Vec<u64>,
}

impl Sid {
    /// Copies the SID at `src`.
    ///
    /// # Safety
    ///
    /// `src` must point to a valid SID for the duration of the call.
    unsafe fn copy_from(src: PSID) -> io::Result<Self> {
        // SAFETY: the caller guarantees `src` is a valid SID.
        if unsafe { IsValidSid(src) } == 0 {
            return Err(io::Error::other("invalid SID"));
        }
        // SAFETY: as above.
        let len = unsafe { GetLengthSid(src) };
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` has room for `len` bytes; `src` is valid.
        if unsafe { CopySid(len, buf.as_mut_ptr().cast(), src) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buf })
    }

    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Self> {
        let mut buf = vec![0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `buf` holds SECURITY_MAX_SID_SIZE bytes, as `size` says;
        // no domain SID is needed for the built-in SIDs used here.
        if unsafe { CreateWellKnownSid(kind, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buf })
    }

    fn as_psid(&self) -> PSID {
        // The Win32 functions take PSID as *mut but do not write through it
        // in the calls made here (EqualSid, ConvertSidToStringSidW).
        self.buf.as_ptr().cast_mut().cast()
    }

    fn to_sddl(&self) -> io::Result<String> {
        sid_to_string(self.as_psid())
    }
}

/// `S-1-5-...` form of a SID.
fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut out: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid SID (callers pass owned SIDs or SIDs inside a
    // DACL that is still alive); `out` receives a LocalAlloc'd string.
    if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = LocalBox(out.cast());
    let mut n = 0usize;
    // SAFETY: the API returns a NUL-terminated UTF-16 string.
    while unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `out` points to `n` initialised u16 values (checked above).
    let s = unsafe { std::slice::from_raw_parts(out, n) };
    Ok(String::from_utf16_lossy(s))
}

/// The user SID of this process's token.
fn current_user() -> io::Result<Sid> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
    // closing; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded, so `token` is an open handle that
    // nothing else owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut len = 0u32;
    // SAFETY: a size query: a null buffer of length 0 is allowed and the call
    // only writes `len`. It is expected to fail with ERROR_INSUFFICIENT_BUFFER.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut len,
        )
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `len` bytes, aligned for TOKEN_USER.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points
    // into the same buffer, which outlives this copy.
    unsafe {
        let tu = &*buf.as_ptr().cast::<TOKEN_USER>();
        Sid::copy_from(tu.User.Sid)
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let os: &OsStr = path.as_os_str();
    let mut w: Vec<u16> = os.encode_wide().collect();
    if w.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    w.push(0);
    Ok(w)
}

/// Creates `path` (which must not exist) for writing, with a protected DACL
/// granting full control to the current user and `SYSTEM` only.
pub(crate) fn create_new_private(path: &Path) -> io::Result<File> {
    let user = current_user()?.to_sddl()?;
    // D:P = protected DACL (inheritable entries of the parent are ignored).
    // FA = FILE_ALL_ACCESS. SY = LocalSystem.
    let sddl: Vec<u16> = format!("D:P(A;;FA;;;{user})(A;;FA;;;SY)")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd
    // self-relative security descriptor; the size output is optional.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sd = LocalBox(sd);
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let wpath = wide_path(path)?;
    // SAFETY: `wpath` is NUL-terminated; `sa` and the descriptor it points to
    // live until the call returns; no template handle.
    let h = unsafe {
        CreateFileW(
            wpath.as_ptr(),
            GENERIC_WRITE,
            0,
            &sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW succeeded, so `h` is an open file handle that
    // nothing else owns.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(h) }))
}

/// Well-known names for the SIDs most likely to show up in an error.
fn describe(sid: &str) -> String {
    let name = match sid {
        "S-1-1-0" => "Everyone",
        "S-1-5-7" => "ANONYMOUS LOGON",
        "S-1-5-4" => "INTERACTIVE",
        "S-1-5-11" => "Authenticated Users",
        "S-1-5-32-545" => "BUILTIN\\Users",
        "S-1-5-32-546" => "BUILTIN\\Guests",
        "S-1-3-0" => "CREATOR OWNER",
        "S-1-3-4" => "OWNER RIGHTS",
        _ => return sid.to_owned(),
    };
    format!("{name} ({sid})")
}

/// Refuses `file` unless only the current user, `SYSTEM` and
/// `BUILTIN\Administrators` may read, change or re-permission it.
pub(crate) fn check_private(file: &File, path: &Path) -> Result<(), IdentityError> {
    let io_err = |source: io::Error| IdentityError::Io {
        path: path.to_path_buf(),
        source,
    };
    let insecure = |trustee: String| IdentityError::InsecureAcl {
        path: path.to_path_buf(),
        trustee,
    };
    let allowed = [
        current_user().map_err(io_err)?,
        Sid::well_known(WinLocalSystemSid).map_err(io_err)?,
        Sid::well_known(WinBuiltinAdministratorsSid).map_err(io_err)?,
    ];

    let mut dacl: *mut ACL = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `file` is an open handle with READ_CONTROL (File::open asks for
    // GENERIC_READ). `dacl` points into `sd`, which the system allocates with
    // LocalAlloc and which `_sd` frees after the last use of `dacl`.
    let rc = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io_err(io::Error::from_raw_os_error(rc as i32)));
    }
    let _sd = LocalBox(sd);
    if dacl.is_null() {
        return Err(insecure("everyone (the file has no DACL)".into()));
    }
    let mut info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` is a valid ACL inside `sd`; `info` is the matching
    // output structure for AclSizeInformation.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io_err(io::Error::last_os_error()));
    }
    for i in 0..info.AceCount {
        let mut ace: *mut core::ffi::c_void = ptr::null_mut();
        // SAFETY: `i` < AceCount of a valid ACL; `ace` receives a pointer into
        // the ACL.
        if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
            return Err(io_err(io::Error::last_os_error()));
        }
        // SAFETY: every ACE starts with an ACE_HEADER (u8, u8, u16; the ACL
        // keeps ACEs 4-byte aligned).
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue; // applies to children only, not to this file
        }
        match header.AceType {
            ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {}
            ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                // Directory-service ACEs; never set on files by Windows.
                return Err(insecure("an object-specific allow entry".into()));
            }
            _ => continue, // deny entries only take access away
        }
        // ACCESS_ALLOWED_ACE and ACCESS_ALLOWED_CALLBACK_ACE share this
        // layout: header, u32 mask, then the SID (callback data follows it).
        // SAFETY: the type check above guarantees this layout; the mask is
        // at offset 4 and the SID starts at offset 8, inside the ACE.
        let (mask, sid) = unsafe {
            let base = ace.cast::<u8>();
            let mask = base.add(4).cast::<u32>().read_unaligned();
            (mask, base.add(8).cast::<core::ffi::c_void>())
        };
        if mask & SENSITIVE_ACCESS == 0 {
            continue;
        }
        // SAFETY: `sid` points to the SID stored in a valid ACE, and the
        // allowed SIDs are owned, valid SIDs.
        let ok = allowed
            .iter()
            .any(|a| unsafe { EqualSid(a.as_psid(), sid) } != 0);
        if !ok {
            let name =
                sid_to_string(sid).map_or_else(|_| "an unknown account".into(), |s| describe(&s));
            return Err(insecure(name));
        }
    }
    Ok(())
}
