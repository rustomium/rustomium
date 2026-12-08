//! Windows sandbox: a restricted, low-integrity primary token and a job
//! object, applied when the child is created (see
//! [`rustomium_ipc::os::Command::token`] / [`job`](rustomium_ipc::os::Command::job)).
//!
//! **Strict** (renderer): every group of the browser's token except
//! `BUILTIN\Users`, `Everyone` and the logon session is deny-only, the user
//! SID is deny-only, all privileges but `SeChangeNotifyPrivilege` are
//! removed, and the only *restricting* SID is `BUILTIN\Users`. An access
//! check must pass for both the normal and the restricting SIDs, so the
//! process can read what every user may read (system DLLs, `C:\Windows\Fonts`,
//! the browser's install directory) but not the user's profile, and it
//! cannot open the AFD device that sockets need (its ACL grants
//! `Everyone`/`RESTRICTED`, not `Users`). The token has low integrity, so it
//! cannot write to medium-integrity objects either.
//!
//! **Medium** (network service): admin groups deny-only, privileges removed,
//! low integrity. It may read files (`file:` navigations) and use the
//! network but not modify the profile.
//!
//! Both run in a job object: one active process (no children), kill on job
//! close (children die with the browser), die on unhandled exception, a
//! memory cap and all UI restrictions (no clipboard, global atoms, desktop
//! switching, foreign USER handles, system parameters).
//!
//! Renderers also turn win32k system calls off once started
//! ([`disable_win32k`]): the browser executable loads `user32.dll` and
//! `gdi32.dll` (and the system DLLs that import them) on first use only,
//! so a renderer never loads them, and the policy can be set while they
//! are not loaded.
//!
//! Not done yet (tracked in docs/03 §1): an alternate desktop and the other
//! process mitigation policies. Renderers run
//! oxide-js's baseline JIT, so their mitigations must not include the
//! dynamic-code policy ("arbitrary code guard",
//! `PROCESS_CREATION_MITIGATION_POLICY_PROHIBIT_DYNAMIC_CODE_ALWAYS_ON`):
//! with it the JIT's start-up probe fails and the engine interprets (the
//! escape tests check that JIT code runs in the sandbox).

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, CreateRestrictedToken,
    CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetLengthSid, GetTokenInformation,
    InitializeAcl, PSID, RevertToSelf, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES,
    SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_IMPERSONATE, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TOKEN_USER, TokenDefaultDacl, TokenGroups, TokenImpersonation,
    TokenIntegrityLevel, TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinUsersSid, WinLocalSystemSid,
    WinLowLabelSid, WinRestrictedCodeSid, WinWorldSid,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{SE_GROUP_INTEGRITY, SE_GROUP_LOGON_ID};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::Level;

fn check(ok: i32) -> io::Result<()> {
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// A well-known SID in an owned, suitably sized and aligned buffer.
struct Sid(Vec<u64>);

impl Sid {
    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Sid> {
        let mut buf = vec![0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `buf` has SECURITY_MAX_SID_SIZE writable bytes, as `size` says.
        check(unsafe {
            CreateWellKnownSid(kind, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
        })?;
        Ok(Sid(buf))
    }

    fn psid(&self) -> PSID {
        self.0.as_ptr() as PSID
    }
}

/// Reads a variable-length token information class into an aligned buffer.
fn token_info(token: &OwnedHandle, class: i32) -> io::Result<Vec<u64>> {
    let h = token.as_raw_handle() as HANDLE;
    let mut size = 0u32;
    // SAFETY: a null buffer of length 0 queries the size (expected failure).
    unsafe { GetTokenInformation(h, class, ptr::null_mut(), 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: `buf` has at least `size` writable bytes, 8-byte aligned (enough
    // for every token information structure).
    check(unsafe { GetTokenInformation(h, class, buf.as_mut_ptr().cast(), size, &mut size) })?;
    Ok(buf)
}

/// The tokens a child of `level` is created with: the primary token and,
/// for strict children, a less restricted impersonation token for the main
/// thread. Windows cannot initialize a process whose only restricting SID
/// is `Users` (the loader needs objects granted to `Everyone`/`RESTRICTED`),
/// so the main thread starts impersonating the initial token and drops it
/// in [`crate::lockdown`] (`RevertToSelf`), before the child starts other
/// threads or touches web content; from then on only the primary token
/// applies.
pub(crate) fn tokens(level: Level) -> io::Result<(OwnedHandle, Option<OwnedHandle>)> {
    let primary = restricted_token(level, Restrict::Users)?;
    let initial = match level {
        Level::Strict => Some(impersonation(restricted_token(level, Restrict::Initial)?)?),
        Level::Medium | Level::Gpu | Level::Device => None,
    };
    Ok((primary, initial))
}

/// The tokens of a renderer in its AppContainer: the process becomes an
/// AppContainer from a *restricted* primary token whose only restricting
/// SID is `RESTRICTED`, which no file ACL of the system grants. The access
/// check of a restricted AppContainer token must pass for the AppContainer,
/// the normal SIDs *and* the restricting SIDs, so once the main thread
/// drops its initial token ([`lower_token`]) the renderer cannot open any
/// file: not the font directory (`C:\Windows\Fonts` grants "ALL
/// APPLICATION PACKAGES" and "ALL RESTRICTED APPLICATION PACKAGES" read
/// access exactly like `System32`, so no AppContainer setting can tell them
/// apart), not system DLLs (images it needs are loaded before), not the
/// browser's directory. Its installed fonts come from the browser's font
/// service (D-31). Registry keys that grant `RESTRICTED` read access (most
/// of `HKLM\Software`) stay readable.
///
/// The main thread starts impersonating the initial token of
/// [`tokens`] (`Users`, `Everyone`, `RESTRICTED`) made an AppContainer
/// token of the same container (a process in a container cannot
/// impersonate a token outside it), so the loader can map the
/// executable's imports.
pub(crate) fn lockdown_tokens(container: &[u8]) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let primary = restricted_token(Level::Strict, Restrict::Lockdown)?;
    let initial = restricted_token(Level::Strict, Restrict::Initial)?;
    let initial = impersonation(lowbox(&initial, container)?)?;
    Ok((primary, initial))
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    // ntdll (documented in the WDK's ntifs.h as `NtCreateLowBoxToken`):
    // makes an AppContainer ("lowbox") token from `existing`.
    fn NtCreateLowBoxToken(
        token: *mut HANDLE,
        existing: HANDLE,
        desired_access: u32,
        object_attributes: *const core::ffi::c_void,
        package_sid: PSID,
        capability_count: u32,
        capabilities: *const SID_AND_ATTRIBUTES,
        handle_count: u32,
        handles: *const HANDLE,
    ) -> i32;
}

/// `token` as a token of the AppContainer with SID `container` (no
/// capabilities).
fn lowbox(token: &OwnedHandle, container: &[u8]) -> io::Result<OwnedHandle> {
    const TOKEN_ALL_ACCESS: u32 = 0xF01FF;
    let mut out: HANDLE = ptr::null_mut();
    // The SID bytes are copied into an aligned buffer the call can read.
    let mut sid = vec![0u64; container.len().div_ceil(8)];
    // SAFETY: `sid` has at least `container.len()` bytes; the regions do
    // not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(container.as_ptr(), sid.as_mut_ptr().cast(), container.len())
    };
    // SAFETY: `token` is a valid token handle; `sid` holds a valid SID
    // (from the AppContainer profile); no attributes, capabilities or
    // handles; `out` is a valid out-pointer.
    let status = unsafe {
        NtCreateLowBoxToken(
            &mut out,
            token.as_raw_handle() as HANDLE,
            TOKEN_ALL_ACCESS,
            ptr::null(),
            sid.as_mut_ptr().cast(),
            0,
            ptr::null(),
            0,
            ptr::null(),
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "NtCreateLowBoxToken: {status:#x}"
        )));
    }
    // SAFETY: the call succeeded; the handle is ours.
    Ok(unsafe { OwnedHandle::from_raw_handle(out.cast()) })
}

fn impersonation(token: OwnedHandle) -> io::Result<OwnedHandle> {
    let mut imp: HANDLE = ptr::null_mut();
    // SAFETY: valid token handle; null attributes; valid out-pointer.
    check(unsafe {
        DuplicateTokenEx(
            token.as_raw_handle() as HANDLE,
            0,
            ptr::null(),
            SecurityImpersonation,
            TokenImpersonation,
            &mut imp,
        )
    })?;
    // SAFETY: DuplicateTokenEx succeeded; the handle is ours.
    Ok(unsafe { OwnedHandle::from_raw_handle(imp.cast()) })
}

/// The restricting SIDs of a strict token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restrict {
    /// `Users`: what every user may read (the restricted-token sandbox).
    Users,
    /// `Users`, `Everyone` and `RESTRICTED`: process start-up only.
    Initial,
    /// `RESTRICTED` only: no files at all (see [`lockdown_tokens`]).
    Lockdown,
}

/// Drops the main thread's initial impersonation token (see [`tokens`]).
pub(crate) fn lower_token() -> io::Result<()> {
    // SAFETY: RevertToSelf has no preconditions; without impersonation it
    // is a no-op.
    check(unsafe { RevertToSelf() })
}

/// Builds a restricted token for `level` with the restricting SIDs of
/// `restrict` (strict level only).
fn restricted_token(level: Level, restrict_to: Restrict) -> io::Result<OwnedHandle> {
    let mut raw: HANDLE = ptr::null_mut();
    // SAFETY: pseudo-handle of the current process; valid out-pointer.
    check(unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_IMPERSONATE,
            &mut raw,
        )
    })?;
    // SAFETY: OpenProcessToken succeeded; the handle is ours.
    let token = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };

    let users = Sid::well_known(WinBuiltinUsersSid)?;
    let world = Sid::well_known(WinWorldSid)?;
    let system = Sid::well_known(WinLocalSystemSid)?;
    let low = Sid::well_known(WinLowLabelSid)?;
    let restricted_code = Sid::well_known(WinRestrictedCodeSid)?;
    let groups_buf = token_info(&token, TokenGroups)?;
    let user_buf = token_info(&token, TokenUser)?;
    // SAFETY: GetTokenInformation(TokenGroups) filled the buffer with a
    // TOKEN_GROUPS header followed by `GroupCount` entries.
    let groups: &[SID_AND_ATTRIBUTES] = unsafe {
        let g = &*(groups_buf.as_ptr() as *const TOKEN_GROUPS);
        std::slice::from_raw_parts(g.Groups.as_ptr(), g.GroupCount as usize)
    };
    // SAFETY: GetTokenInformation(TokenUser) filled the buffer with a TOKEN_USER.
    let user: PSID = unsafe { (*(user_buf.as_ptr() as *const TOKEN_USER)).User.Sid };

    let equal = |a: PSID, b: &Sid| -> bool {
        // SAFETY: both are valid SIDs; lengths come from GetLengthSid.
        unsafe {
            let (la, lb) = (GetLengthSid(a), GetLengthSid(b.psid()));
            la == lb
                && std::slice::from_raw_parts(a as *const u8, la as usize)
                    == std::slice::from_raw_parts(b.psid() as *const u8, lb as usize)
        }
    };

    let mut deny: Vec<SID_AND_ATTRIBUTES> = Vec::new();
    let mut restrict: Vec<SID_AND_ATTRIBUTES> = Vec::new();
    match level {
        Level::Strict => {
            deny.push(SID_AND_ATTRIBUTES {
                Sid: user,
                Attributes: 0,
            });
            for g in groups {
                let keep = (g.Attributes as i32 & SE_GROUP_INTEGRITY) != 0
                    || (g.Attributes as i32 & SE_GROUP_LOGON_ID) == SE_GROUP_LOGON_ID
                    || equal(g.Sid, &users)
                    || equal(g.Sid, &world);
                if !keep {
                    deny.push(SID_AND_ATTRIBUTES {
                        Sid: g.Sid,
                        Attributes: 0,
                    });
                }
            }
            if restrict_to != Restrict::Lockdown {
                restrict.push(SID_AND_ATTRIBUTES {
                    Sid: users.psid(),
                    Attributes: 0,
                });
            }
            if restrict_to == Restrict::Lockdown {
                restrict.push(SID_AND_ATTRIBUTES {
                    Sid: restricted_code.psid(),
                    Attributes: 0,
                });
            }
            if restrict_to == Restrict::Initial {
                for sid in [&world, &restricted_code] {
                    restrict.push(SID_AND_ATTRIBUTES {
                        Sid: sid.psid(),
                        Attributes: 0,
                    });
                }
            }
        }
        Level::Medium | Level::Gpu | Level::Device => {
            // Only the administrator-like groups: DISABLE_MAX_PRIVILEGE plus
            // deny-only for every group except Users/Everyone/logon/integrity
            // would break file access granted to the user, which the network
            // service needs for file: navigations.
        }
    }

    let mut restricted: HANDLE = ptr::null_mut();
    // SAFETY: the SID arrays point into buffers (`groups_buf`, `user_buf`,
    // the `Sid`s) that outlive the call; counts match the arrays.
    check(unsafe {
        CreateRestrictedToken(
            token.as_raw_handle() as HANDLE,
            DISABLE_MAX_PRIVILEGE,
            deny.len() as u32,
            if deny.is_empty() {
                ptr::null()
            } else {
                deny.as_ptr()
            },
            0,
            ptr::null(),
            restrict.len() as u32,
            if restrict.is_empty() {
                ptr::null()
            } else {
                restrict.as_ptr()
            },
            &mut restricted,
        )
    })?;
    // SAFETY: CreateRestrictedToken succeeded; the handle is ours.
    let restricted = unsafe { OwnedHandle::from_raw_handle(restricted.cast()) };
    let rh = restricted.as_raw_handle() as HANDLE;

    // Low integrity (not for device access: the camera Frame Server and
    // audio endpoint activation refuse low-integrity callers).
    if level == Level::Device {
        return Ok(restricted);
    }
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.psid(),
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    };
    // SAFETY: `label` and the SID it points to are valid for the call; the
    // size covers the structure plus the SID.
    check(unsafe {
        SetTokenInformation(
            rh,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            (size_of::<TOKEN_MANDATORY_LABEL>() as u32) + GetLengthSid(low.psid()),
        )
    })?;

    // Default DACL for objects the child creates: SYSTEM, the user and (so
    // that the restricting check passes for its own objects) Users and
    // RESTRICTED.
    if level == Level::Strict {
        let sids = [system.psid(), user, users.psid(), restricted_code.psid()];
        let mut acl_size = size_of::<ACL>() as u32;
        for s in sids {
            // SAFETY: valid SIDs.
            acl_size += size_of::<ACCESS_ALLOWED_ACE>() as u32 - 4 + unsafe { GetLengthSid(s) };
        }
        let mut acl_buf = vec![0u64; (acl_size as usize).div_ceil(8)];
        let acl = acl_buf.as_mut_ptr() as *mut ACL;
        // SAFETY: `acl_buf` holds `acl_size` writable, aligned bytes.
        check(unsafe { InitializeAcl(acl, acl_size, ACL_REVISION) })?;
        for s in sids {
            // SAFETY: `acl` was initialized with room for these ACEs; `s` is valid.
            check(unsafe { AddAccessAllowedAce(acl, ACL_REVISION, GENERIC_ALL, s) })?;
        }
        let dacl = TOKEN_DEFAULT_DACL { DefaultDacl: acl };
        // SAFETY: `dacl` points to the initialized ACL in `acl_buf`.
        check(unsafe {
            SetTokenInformation(
                rh,
                TokenDefaultDacl,
                (&raw const dacl).cast(),
                size_of::<TOKEN_DEFAULT_DACL>() as u32,
            )
        })?;
    }
    Ok(restricted)
}

/// The DLLs whose loading connects a process to win32k (their
/// initialization makes win32k system calls).
const WIN32K_MODULES: &[&str] = &["user32.dll", "gdi32.dll", "imm32.dll"];

/// Turns win32k system calls off for the rest of the process's life
/// (`ProcessSystemCallDisablePolicy`, `DisallowWin32kSystemCalls`): window,
/// GDI and input calls fail from now on, and `user32.dll` or `gdi32.dll`
/// can no longer be loaded. Windows refuses (`ERROR_WRITE_PROTECT`) once
/// `user32.dll` has initialized in the process.
pub(crate) fn disable_win32k() -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        ProcessSystemCallDisablePolicy, SetProcessMitigationPolicy,
    };
    // PROCESS_MITIGATION_SYSTEM_CALL_DISABLE_POLICY: bit 0 is
    // DisallowWin32kSystemCalls.
    let policy: u32 = 1;
    // SAFETY: the buffer is the policy's 4-byte flags word, valid for the call.
    check(unsafe {
        SetProcessMitigationPolicy(
            ProcessSystemCallDisablePolicy,
            (&raw const policy).cast(),
            size_of::<u32>(),
        )
    })
}

/// Whether win32k system calls are off for this process.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn win32k_disabled() -> bool {
    use windows_sys::Win32::System::Threading::{
        GetProcessMitigationPolicy, ProcessSystemCallDisablePolicy,
    };
    let mut policy: u32 = 0;
    // SAFETY: pseudo-handle of this process; the buffer is the policy's
    // 4-byte flags word.
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            ProcessSystemCallDisablePolicy,
            (&raw mut policy).cast(),
            size_of::<u32>(),
        )
    };
    ok != 0 && policy & 1 != 0
}

/// The DLLs of [`WIN32K_MODULES`] loaded in this process (what keeps
/// [`disable_win32k`] from working).
pub(crate) fn win32k_modules() -> Vec<&'static str> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    WIN32K_MODULES
        .iter()
        .copied()
        .filter(|m| {
            let name = wide(std::ffi::OsStr::new(m));
            // SAFETY: NUL-terminated name; no reference is taken.
            !unsafe { GetModuleHandleW(name.as_ptr()) }.is_null()
        })
        .collect()
}

/// Creates the job object for `level`.
pub(crate) fn job(level: Level) -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name create an unnamed, non-inheritable job.
    let h = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateJobObjectW succeeded; the handle is ours.
    let job = unsafe { OwnedHandle::from_raw_handle(h.cast()) };
    // SAFETY: zero is a valid bit pattern for this plain C struct.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = level.memory_limit();
    // SAFETY: valid job handle; `limits` is fully initialized and sized.
    check(unsafe {
        SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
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
    // SAFETY: valid job handle; `ui` is fully initialized and sized.
    check(unsafe {
        SetInformationJobObject(
            h,
            JobObjectBasicUIRestrictions,
            (&raw const ui).cast(),
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
        )
    })?;
    Ok(job)
}

/// Name of the AppContainer profile strict children run in.
const APPCONTAINER_NAME: &str = "rustomium.sandbox.strict";

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// The SID of the strict AppContainer profile (created on first use, in
/// the user profile like the profile of any packaged app), with
/// read/execute access granted to `exe` and its directory so the child can
/// start.
pub(crate) fn appcontainer(exe: &std::path::Path) -> io::Result<Vec<u8>> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, PoisonError};
    // Created once per executable and process, under a lock: a child
    // started while the profile is still being registered fails.
    static DONE: Mutex<Option<HashMap<PathBuf, Vec<u8>>>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = done.get_or_insert_with(HashMap::new);
    if let Some(sid) = cache.get(exe) {
        return Ok(sid.clone());
    }
    let sid = create_appcontainer(exe)?;
    cache.insert(exe.to_owned(), sid.clone());
    Ok(sid)
}

fn create_appcontainer(exe: &std::path::Path) -> io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::FreeSid;
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    };
    let name = wide(std::ffi::OsStr::new(APPCONTAINER_NAME));
    let mut sid: PSID = ptr::null_mut();
    // SAFETY: NUL-terminated strings; no capabilities; valid out-pointer.
    let hr = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            ptr::null(),
            0,
            &mut sid,
        )
    };
    const ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;
    if hr == ALREADY_EXISTS {
        // SAFETY: NUL-terminated name; valid out-pointer.
        let hr = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
        if hr < 0 {
            return Err(io::Error::other(format!("AppContainer SID: {hr:#x}")));
        }
    } else if hr < 0 {
        return Err(io::Error::other(format!("AppContainer profile: {hr:#x}")));
    }
    // SAFETY: `sid` is a valid SID returned above.
    let bytes = unsafe {
        std::slice::from_raw_parts(sid as *const u8, GetLengthSid(sid) as usize).to_vec()
    };
    // SAFETY: SIDs from CreateAppContainerProfile and
    // DeriveAppContainerSidFromAppContainerName are freed with FreeSid, once.
    unsafe { FreeSid(sid) };
    let sid = bytes.as_ptr() as PSID;
    if let Some(dir) = exe.parent() {
        grant_read_execute(dir, sid)?;
    }
    grant_read_execute(exe, sid)?;
    Ok(bytes)
}

/// Adds an allow ACE (read + execute, not inherited) for `sid` to the DACL
/// of `path` unless one exists. Uses `SetFileSecurityW`, which does not
/// walk the children of a directory.
fn grant_read_execute(path: &std::path::Path, sid: PSID) -> io::Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
        SE_FILE_OBJECT, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce, InitializeSecurityDescriptor,
        SECURITY_DESCRIPTOR, SetFileSecurityW, SetSecurityDescriptorDacl,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ};

    struct Local(*mut core::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocated by the security APIs with LocalAlloc; freed once.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    let wpath = wide(path.as_os_str());
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut sd: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: NUL-terminated path; valid out-pointers; `sd` is freed by `Local`.
    let err = unsafe {
        GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let _sd = Local(sd);
    if !dacl.is_null() {
        // An allow ACE granting read + execute either to this container's SID
        // or to ALL APPLICATION PACKAGES (S-1-15-2-1, which every AppContainer
        // token carries) is enough. Installers grant the latter on `{app}`, so
        // a per-machine install under Program Files works without the browser
        // needing rights to change the ACL itself.
        let any_package =
            Sid::well_known(windows_sys::Win32::Security::WinBuiltinAnyPackageSid).ok();
        let needed = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
        // SAFETY: `dacl` points into `sd`, which is alive; indices are below
        // AceCount; an access-allowed ACE (type 0) is ACE_HEADER (4 bytes),
        // Mask (u32 at offset 4), then the SID at offset 8. `any_package`
        // (when present) is a valid SID buffer that outlives the closure.
        let present = unsafe {
            (0..u32::from((*dacl).AceCount)).any(|i| {
                let mut ace: *mut core::ffi::c_void = ptr::null_mut();
                if GetAce(dacl, i, &mut ace) == 0 || (*(ace as *const ACE_HEADER)).AceType != 0 {
                    return false;
                }
                let mask = ptr::read_unaligned((ace as *const u8).add(4).cast::<u32>());
                if mask & needed != needed {
                    return false;
                }
                let ace_sid = (ace as *mut u8).add(8).cast();
                EqualSid(ace_sid, sid) != 0
                    || any_package
                        .as_ref()
                        .is_some_and(|p| EqualSid(ace_sid, p.psid()) != 0)
            })
        };
        if present {
            return Ok(());
        }
    }
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    };
    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: one valid entry; `dacl` is the current DACL (or null); the new
    // ACL is freed by `Local`.
    let err = unsafe { SetEntriesInAclW(1, &ea, dacl, &mut new_dacl) };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let _new = Local(new_dacl.cast());
    // SAFETY: zero is a valid bit pattern; initialized below.
    let mut desc: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let pdesc = (&raw mut desc).cast();
    // SAFETY: `desc` is a SECURITY_DESCRIPTOR-sized buffer.
    check(unsafe { InitializeSecurityDescriptor(pdesc, 1) })?;
    // SAFETY: `pdesc` is initialized; `new_dacl` is a valid ACL that outlives its use.
    check(unsafe { SetSecurityDescriptorDacl(pdesc, 1, new_dacl, 0) })?;
    // SAFETY: NUL-terminated path; a valid absolute security descriptor.
    check(unsafe { SetFileSecurityW(wpath.as_ptr(), DACL_SECURITY_INFORMATION, pdesc) })
}

#[cfg(test)]
mod acl_tests {
    use super::*;
    use std::process::Command;

    fn icacls(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("icacls")
            .arg(dir)
            .args(args)
            .output()
            .expect("icacls runs");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rustomium-acl-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).expect("temp dir");
        d
    }

    /// An installer's grant to ALL APPLICATION PACKAGES (S-1-15-2-1) counts:
    /// nothing is added, so per-machine installs don't need ACL rights.
    #[test]
    fn existing_all_application_packages_grant_is_accepted() {
        let guests = Sid::well_known(windows_sys::Win32::Security::WinBuiltinGuestsSid).unwrap();

        let with_grant = temp_dir("pkg");
        icacls(&with_grant, &["/grant", "*S-1-15-2-1:(OI)(CI)(RX)"]);
        grant_read_execute(&with_grant, guests.psid()).unwrap();
        let acl = icacls(&with_grant, &[]);
        assert!(
            !acl.contains("Guests") && !acl.contains("S-1-5-32-546"),
            "{acl}"
        );

        // Control: without that grant, the container SID is added.
        let without = temp_dir("plain");
        grant_read_execute(&without, guests.psid()).unwrap();
        let acl = icacls(&without, &[]);
        assert!(
            acl.contains("Guests") || acl.contains("S-1-5-32-546"),
            "{acl}"
        );

        std::fs::remove_dir_all(&with_grant).ok();
        std::fs::remove_dir_all(&without).ok();
    }
}
