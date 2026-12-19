//! Windows' WebAuthn API (`webauthn.dll`, Windows 10 1903 and later):
//! `WebAuthNAuthenticatorMakeCredential` and
//! `WebAuthNAuthenticatorGetAssertion`, which show Windows' own dialogs
//! (Windows Hello, security keys, phones) owned by the browser window.
//! The library is loaded when first needed, so a Windows without it has
//! no authenticator rather than no browser.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use rustomium_features::webauthn::{
    self as wa, Asserted, Caller, CreateOptions, Created, Error, GetOptions, Requirement,
};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Networking::WindowsWebServices::*;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::{BOOL, GUID, HRESULT, PCWSTR};

type MakeCredentialFn = unsafe extern "system" fn(
    HWND,
    *const WEBAUTHN_RP_ENTITY_INFORMATION,
    *const WEBAUTHN_USER_ENTITY_INFORMATION,
    *const WEBAUTHN_COSE_CREDENTIAL_PARAMETERS,
    *const WEBAUTHN_CLIENT_DATA,
    *const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS,
    *mut *mut WEBAUTHN_CREDENTIAL_ATTESTATION,
) -> HRESULT;
type GetAssertionFn = unsafe extern "system" fn(
    HWND,
    PCWSTR,
    *const WEBAUTHN_CLIENT_DATA,
    *const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS,
    *mut *mut WEBAUTHN_ASSERTION,
) -> HRESULT;
type FreeAttestationFn = unsafe extern "system" fn(*const WEBAUTHN_CREDENTIAL_ATTESTATION);
type FreeAssertionFn = unsafe extern "system" fn(*const WEBAUTHN_ASSERTION);
type ApiVersionFn = unsafe extern "system" fn() -> u32;
type IsUvpaaFn = unsafe extern "system" fn(*mut BOOL) -> HRESULT;
type CancellationIdFn = unsafe extern "system" fn(*mut GUID) -> HRESULT;
type CancelFn = unsafe extern "system" fn(*const GUID) -> HRESULT;
/// What `GetProcAddress` returns.
type RawProc = unsafe extern "system" fn() -> isize;

/// The functions of `webauthn.dll`.
struct Api {
    version: u32,
    make_credential: MakeCredentialFn,
    get_assertion: GetAssertionFn,
    free_attestation: FreeAttestationFn,
    free_assertion: FreeAssertionFn,
    is_uvpaa: IsUvpaaFn,
    cancellation_id: CancellationIdFn,
    cancel: CancelFn,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let name: Vec<u16> = "webauthn.dll\0".encode_utf16().collect();
        // SAFETY: `name` is a NUL-terminated UTF-16 string; loading from
        // System32 only. The module is never freed (the function pointers
        // below stay valid for the process's lifetime).
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        let proc = |name: &[u8]| {
            // SAFETY: `module` is a loaded module and `name` a
            // NUL-terminated ASCII name.
            unsafe { GetProcAddress(module, name.as_ptr()) }
        };
        // SAFETY: each pointer is the export of that name, whose signature
        // (webauthn.h) is the function type it is transmuted to.
        unsafe {
            let version = std::mem::transmute::<RawProc, ApiVersionFn>(proc(
                b"WebAuthNGetApiVersionNumber\0",
            )?);
            Some(Api {
                version: version(),
                make_credential: std::mem::transmute::<RawProc, MakeCredentialFn>(proc(
                    b"WebAuthNAuthenticatorMakeCredential\0",
                )?),
                get_assertion: std::mem::transmute::<RawProc, GetAssertionFn>(proc(
                    b"WebAuthNAuthenticatorGetAssertion\0",
                )?),
                free_attestation: std::mem::transmute::<RawProc, FreeAttestationFn>(proc(
                    b"WebAuthNFreeCredentialAttestation\0",
                )?),
                free_assertion: std::mem::transmute::<RawProc, FreeAssertionFn>(proc(
                    b"WebAuthNFreeAssertion\0",
                )?),
                is_uvpaa: std::mem::transmute::<RawProc, IsUvpaaFn>(proc(
                    b"WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable\0",
                )?),
                cancellation_id: std::mem::transmute::<RawProc, CancellationIdFn>(proc(
                    b"WebAuthNGetCancellationId\0",
                )?),
                cancel: std::mem::transmute::<RawProc, CancelFn>(proc(
                    b"WebAuthNCancelCurrentOperation\0",
                )?),
            })
        }
    })
    .as_ref()
}

/// The cancellation IDs of running ceremonies: tab → ID.
static CANCEL: Mutex<Option<HashMap<u64, GUID>>> = Mutex::new(None);

fn set_cancel(tab: u64, id: Option<GUID>) {
    let mut c = CANCEL.lock().unwrap_or_else(PoisonError::into_inner);
    let map = c.get_or_insert_with(HashMap::new);
    match id {
        Some(id) => {
            map.insert(tab, id);
        }
        None => {
            map.remove(&tab);
        }
    }
}

/// Cancels `tab`'s ceremony.
pub(super) fn cancel(tab: u64) {
    let id = CANCEL
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|m| m.get(&tab).copied());
    if let (Some(api), Some(id)) = (api(), id) {
        // SAFETY: `id` came from `WebAuthNGetCancellationId`.
        unsafe { (api.cancel)(&id) };
    }
}

fn new_cancellation(tab: u64) -> Option<GUID> {
    let api = api()?;
    let mut id = GUID {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };
    // SAFETY: `id` is a valid out pointer.
    let hr = unsafe { (api.cancellation_id)(&mut id) };
    if hr < 0 {
        return None;
    }
    set_cancel(tab, Some(id));
    Some(id)
}

/// Whether Windows Hello (a user-verifying platform authenticator) is
/// available.
pub(super) fn user_verifying_platform() -> bool {
    let Some(api) = api() else {
        return false;
    };
    let mut available: BOOL = 0;
    // SAFETY: `available` is a valid out pointer.
    let hr = unsafe { (api.is_uvpaa)(&mut available) };
    hr >= 0 && available != 0
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn error_of(hr: HRESULT) -> Error {
    // NTE_EXISTS, NTE_NOT_SUPPORTED, NTE_INVALID_PARAMETER.
    match hr as u32 {
        0x8009_000F => (
            "InvalidStateError".into(),
            "The authenticator already holds one of the excluded credentials.".into(),
        ),
        0x8009_0029 => (
            "NotSupportedError".into(),
            "The authenticator does not support these options.".into(),
        ),
        _ => wa::not_allowed(),
    }
}

fn uv(r: Requirement) -> u32 {
    match r {
        Requirement::Required => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_REQUIRED,
        Requirement::Preferred => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_PREFERRED,
        Requirement::Discouraged => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_DISCOURAGED,
    }
}

fn transports_mask(list: &[String]) -> u32 {
    list.iter().fold(0, |m, t| {
        m | match t.as_str() {
            "usb" => WEBAUTHN_CTAP_TRANSPORT_USB,
            "nfc" => WEBAUTHN_CTAP_TRANSPORT_NFC,
            "ble" => WEBAUTHN_CTAP_TRANSPORT_BLE,
            "internal" => WEBAUTHN_CTAP_TRANSPORT_INTERNAL,
            "hybrid" => WEBAUTHN_CTAP_TRANSPORT_HYBRID,
            _ => 0,
        }
    })
}

fn transport_name(t: u32) -> Option<&'static str> {
    Some(match t {
        WEBAUTHN_CTAP_TRANSPORT_USB => "usb",
        WEBAUTHN_CTAP_TRANSPORT_NFC => "nfc",
        WEBAUTHN_CTAP_TRANSPORT_BLE => "ble",
        WEBAUTHN_CTAP_TRANSPORT_INTERNAL => "internal",
        WEBAUTHN_CTAP_TRANSPORT_HYBRID => "hybrid",
        _ => return None,
    })
}

/// Credential descriptor lists in both of the API's forms (the legacy one
/// for old versions, the extended one with transports). Owns what the
/// pointers point to.
struct Descriptors {
    legacy: Vec<WEBAUTHN_CREDENTIAL>,
    ex: Vec<WEBAUTHN_CREDENTIAL_EX>,
    ex_ptrs: Vec<*mut WEBAUTHN_CREDENTIAL_EX>,
    list: WEBAUTHN_CREDENTIAL_LIST,
}

fn descriptors(list: &[wa::Descriptor]) -> Box<Descriptors> {
    let mut d = Box::new(Descriptors {
        legacy: list
            .iter()
            .map(|c| WEBAUTHN_CREDENTIAL {
                dwVersion: WEBAUTHN_CREDENTIAL_CURRENT_VERSION,
                cbId: c.id.len() as u32,
                pbId: c.id.as_ptr().cast_mut(),
                pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
            })
            .collect(),
        ex: list
            .iter()
            .map(|c| WEBAUTHN_CREDENTIAL_EX {
                dwVersion: WEBAUTHN_CREDENTIAL_EX_CURRENT_VERSION,
                cbId: c.id.len() as u32,
                pbId: c.id.as_ptr().cast_mut(),
                pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
                dwTransports: transports_mask(&c.transports),
            })
            .collect(),
        ex_ptrs: Vec::new(),
        list: WEBAUTHN_CREDENTIAL_LIST {
            cCredentials: 0,
            ppCredentials: std::ptr::null_mut(),
        },
    });
    d.ex_ptrs = d.ex.iter_mut().map(|c| c as *mut _).collect();
    d.list = WEBAUTHN_CREDENTIAL_LIST {
        cCredentials: d.ex_ptrs.len() as u32,
        ppCredentials: d.ex_ptrs.as_mut_ptr(),
    };
    d
}

/// Copies `len` bytes at `ptr` (nothing if null).
///
/// # Safety
///
/// `ptr` must be null or valid for `len` bytes.
unsafe fn copy(ptr: *const u8, len: u32) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        return Vec::new();
    }
    // SAFETY: the caller's contract.
    unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec()
}

/// `authenticatorMakeCredential` through Windows.
pub(super) fn make_credential(
    tab: u64,
    hwnd: isize,
    caller: &Caller,
    o: &CreateOptions,
) -> Result<Created, Error> {
    let api = api().ok_or_else(wa::not_allowed)?;
    let client_data_json = wa::client_data_json("webauthn.create", &o.challenge, caller);
    let rp_id = wide(&o.rp_id);
    let rp_name = wide(&o.rp_name);
    let user_name = wide(&o.user_name);
    let display_name = wide(&o.user_display_name);
    let rp = WEBAUTHN_RP_ENTITY_INFORMATION {
        dwVersion: WEBAUTHN_RP_ENTITY_INFORMATION_CURRENT_VERSION,
        pwszId: rp_id.as_ptr(),
        pwszName: rp_name.as_ptr(),
        pwszIcon: std::ptr::null(),
    };
    let user = WEBAUTHN_USER_ENTITY_INFORMATION {
        dwVersion: WEBAUTHN_USER_ENTITY_INFORMATION_CURRENT_VERSION,
        cbId: o.user_id.len() as u32,
        pbId: o.user_id.as_ptr().cast_mut(),
        pwszName: user_name.as_ptr(),
        pwszIcon: std::ptr::null(),
        pwszDisplayName: display_name.as_ptr(),
    };
    let mut params: Vec<WEBAUTHN_COSE_CREDENTIAL_PARAMETER> = o
        .algs
        .iter()
        .map(|&alg| WEBAUTHN_COSE_CREDENTIAL_PARAMETER {
            dwVersion: WEBAUTHN_COSE_CREDENTIAL_PARAMETER_CURRENT_VERSION,
            pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
            lAlg: alg as i32,
        })
        .collect();
    let cose = WEBAUTHN_COSE_CREDENTIAL_PARAMETERS {
        cCredentialParameters: params.len() as u32,
        pCredentialParameters: params.as_mut_ptr(),
    };
    let client_data = WEBAUTHN_CLIENT_DATA {
        dwVersion: WEBAUTHN_CLIENT_DATA_CURRENT_VERSION,
        cbClientDataJSON: client_data_json.len() as u32,
        pbClientDataJSON: client_data_json.as_ptr().cast_mut(),
        pwszHashAlgId: WEBAUTHN_HASH_ALGORITHM_SHA_256,
    };
    let mut exclude = descriptors(&o.exclude);
    let mut cancel_id = new_cancellation(tab);
    // SAFETY: every field is an integer or a pointer; zero is valid
    // (absent) for each.
    let mut options: WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS = unsafe { std::mem::zeroed() };
    options.dwVersion = match api.version {
        0..=2 => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_3,
        3 => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4,
        _ => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_5,
    };
    options.dwTimeoutMilliseconds = o.timeout_ms;
    options.CredentialList = WEBAUTHN_CREDENTIALS {
        cCredentials: exclude.legacy.len() as u32,
        pCredentials: exclude.legacy.as_mut_ptr(),
    };
    options.pExcludeCredentialList = &mut exclude.list;
    options.dwAuthenticatorAttachment = match o.attachment.as_deref() {
        Some("platform") => WEBAUTHN_AUTHENTICATOR_ATTACHMENT_PLATFORM,
        Some("cross-platform") => WEBAUTHN_AUTHENTICATOR_ATTACHMENT_CROSS_PLATFORM,
        _ => WEBAUTHN_AUTHENTICATOR_ATTACHMENT_ANY,
    };
    options.bRequireResidentKey = (o.resident_key == Requirement::Required).into();
    options.bPreferResidentKey = (o.resident_key == Requirement::Preferred).into();
    options.dwUserVerificationRequirement = uv(o.user_verification);
    options.dwAttestationConveyancePreference = match o.attestation.as_str() {
        "none" => WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_NONE,
        "indirect" => WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_INDIRECT,
        _ => WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_DIRECT,
    };
    if let Some(id) = cancel_id.as_mut() {
        options.pCancellationId = id;
    }
    let mut out: *mut WEBAUTHN_CREDENTIAL_ATTESTATION = std::ptr::null_mut();
    // SAFETY: every pointer points into locals (`rp_id`, `params`,
    // `exclude`, ...) that outlive the call; `out` is a valid out pointer.
    let hr = unsafe {
        (api.make_credential)(
            hwnd as HWND,
            &rp,
            &user,
            &cose,
            &client_data,
            &options,
            &mut out,
        )
    };
    set_cancel(tab, None);
    if hr < 0 || out.is_null() {
        return Err(error_of(hr));
    }
    // SAFETY: `out` is the attestation the call returned; its byte
    // fields are valid for their lengths until it is freed below.
    let made = unsafe {
        let a = &*out;
        let attestation_object = copy(a.pbAttestationObject, a.cbAttestationObject);
        let id = copy(a.pbCredentialId, a.cbCredentialId);
        let transport = if a.dwVersion >= WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_3 {
            transport_name(a.dwUsedTransport)
        } else {
            None
        };
        let resident = (a.dwVersion >= WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_4)
            .then_some(a.bResidentKey != 0);
        (api.free_attestation)(out);
        (attestation_object, id, transport, resident)
    };
    let (attestation_object, id, transport, resident) = made;
    Ok(Created {
        id,
        client_data_json,
        attestation_object,
        transports: transport.map(|t| vec![t.to_owned()]).unwrap_or_default(),
        attachment: transport.map(|t| {
            if t == "internal" {
                "platform"
            } else {
                "cross-platform"
            }
            .to_owned()
        }),
        resident,
    })
}

/// `authenticatorGetAssertion` through Windows.
pub(super) fn get_assertion(
    tab: u64,
    hwnd: isize,
    caller: &Caller,
    o: &GetOptions,
) -> Result<Asserted, Error> {
    let api = api().ok_or_else(wa::not_allowed)?;
    let client_data_json = wa::client_data_json("webauthn.get", &o.challenge, caller);
    let rp_id = wide(&o.rp_id);
    let client_data = WEBAUTHN_CLIENT_DATA {
        dwVersion: WEBAUTHN_CLIENT_DATA_CURRENT_VERSION,
        cbClientDataJSON: client_data_json.len() as u32,
        pbClientDataJSON: client_data_json.as_ptr().cast_mut(),
        pwszHashAlgId: WEBAUTHN_HASH_ALGORITHM_SHA_256,
    };
    let mut allow = descriptors(&o.allow);
    let mut cancel_id = new_cancellation(tab);
    // SAFETY: every field is an integer or a pointer; zero is valid
    // (absent) for each.
    let mut options: WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS = unsafe { std::mem::zeroed() };
    options.dwVersion = match api.version {
        0..=2 => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_4,
        3 => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_5,
        _ => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_6,
    };
    options.dwTimeoutMilliseconds = o.timeout_ms;
    options.CredentialList = WEBAUTHN_CREDENTIALS {
        cCredentials: allow.legacy.len() as u32,
        pCredentials: allow.legacy.as_mut_ptr(),
    };
    if !o.allow.is_empty() {
        options.pAllowCredentialList = &mut allow.list;
    }
    options.dwAuthenticatorAttachment = WEBAUTHN_AUTHENTICATOR_ATTACHMENT_ANY;
    options.dwUserVerificationRequirement = uv(o.user_verification);
    if let Some(id) = cancel_id.as_mut() {
        options.pCancellationId = id;
    }
    let mut out: *mut WEBAUTHN_ASSERTION = std::ptr::null_mut();
    // SAFETY: every pointer points into locals that outlive the call;
    // `out` is a valid out pointer.
    let hr = unsafe {
        (api.get_assertion)(
            hwnd as HWND,
            rp_id.as_ptr(),
            &client_data,
            &options,
            &mut out,
        )
    };
    set_cancel(tab, None);
    if hr < 0 || out.is_null() {
        return Err(error_of(hr));
    }
    // SAFETY: `out` is the assertion the call returned; its byte fields
    // are valid for their lengths until it is freed below.
    let (authenticator_data, signature, id, user_handle, transport) = unsafe {
        let a = &*out;
        let r = (
            copy(a.pbAuthenticatorData, a.cbAuthenticatorData),
            copy(a.pbSignature, a.cbSignature),
            copy(a.Credential.pbId, a.Credential.cbId),
            copy(a.pbUserId, a.cbUserId),
            if a.dwVersion >= WEBAUTHN_ASSERTION_VERSION_3 {
                transport_name(a.dwUsedTransport)
            } else {
                None
            },
        );
        (api.free_assertion)(out);
        r
    };
    Ok(Asserted {
        id,
        client_data_json,
        authenticator_data,
        signature,
        user_handle: (!user_handle.is_empty()).then_some(user_handle),
        attachment: transport.map(|t| {
            if t == "internal" {
                "platform"
            } else {
                "cross-platform"
            }
            .to_owned()
        }),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn availability_can_be_asked_without_a_dialog() {
        // Either answer is fine; the call must not fail or show anything.
        let _ = super::user_verifying_platform();
        if let Some(api) = super::api() {
            assert!(api.version >= 1);
        }
    }
}
