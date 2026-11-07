//! Windows: a job object around each engine process.
//!
//! `kill_on_drop` only works while the node runs its destructors. The job is
//! created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and its only handle is
//! held here, so the kernel kills the engine whenever that handle closes,
//! including when the node itself crashes or is killed. With the sandbox on,
//! the job also allows a single active process (the engine cannot start
//! children), turns unhandled exceptions into process death instead of an
//! error dialog, and restricts UI access. The engine adds its own job,
//! mitigation policies and a Low integrity token after LOAD
//! (`engine/src/sandbox.cpp`, `docs/sandbox.md`).
//!
//! The engine runs unconfined by this job for the moment between
//! `CreateProcess` (inside `tokio::process`) and `AssignProcessToJobObject`.
//! It has read no untrusted input at that point.
//!
//! # Why this module uses `unsafe`
//!
//! The workspace denies `unsafe_code`; the standard library has no job
//! object API and no maintained safe wrapper covers these calls, so this
//! module calls `windows-sys` directly. The `unsafe` is confined to this
//! file and each block states what it relies on.
#![allow(unsafe_code)]

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, SetInformationJobObject,
};

/// A job object that kills its processes when dropped.
#[derive(Debug)]
pub(crate) struct EngineJob(OwnedHandle);

impl EngineJob {
    /// Creates the job and puts `process` (an open process handle with
    /// `PROCESS_SET_QUOTA | PROCESS_TERMINATE`, as returned by
    /// `CreateProcess`) into it. `sandbox` adds the process, error-mode and
    /// UI limits.
    pub(crate) fn assign(process: RawHandle, sandbox: bool) -> io::Result<Self> {
        // SAFETY: no security attributes and no name; returns a new handle
        // or null.
        let h = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW succeeded, so `h` is an open handle that
        // nothing else owns. From here on it is closed on every path.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(h) });

        // All zeroes (Default) is the documented "no limits" value.
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if sandbox {
            info.BasicLimitInformation.LimitFlags |=
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            info.BasicLimitInformation.ActiveProcessLimit = 1;
        }
        job.set(
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
        )?;
        if sandbox {
            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                    | JOB_OBJECT_UILIMIT_EXITWINDOWS
                    | JOB_OBJECT_UILIMIT_GLOBALATOMS
                    | JOB_OBJECT_UILIMIT_HANDLES
                    | JOB_OBJECT_UILIMIT_READCLIPBOARD
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
            };
            job.set(
                JobObjectBasicUIRestrictions,
                (&raw const ui).cast(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>(),
            )?;
        }
        // SAFETY: both handles are open: the job is owned by `job`, and the
        // caller passes the live child's process handle.
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn set(
        &self,
        class: windows_sys::Win32::System::JobObjects::JOBOBJECTINFOCLASS,
        data: *const core::ffi::c_void,
        len: usize,
    ) -> io::Result<()> {
        let len = u32::try_from(len).map_err(io::Error::other)?;
        // SAFETY: `data` points to `len` bytes of the structure that `class`
        // names, borrowed from the caller for the duration of the call.
        if unsafe { SetInformationJobObject(self.0.as_raw_handle(), class, data, len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
