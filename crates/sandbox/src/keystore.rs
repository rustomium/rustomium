//! Protecting secrets at rest with the OS (browser process only): Windows
//! DPAPI in the current user's scope (`CryptProtectData`). Used for the
//! key that encrypts stored cookie values; other platforms report
//! [`std::io::ErrorKind::Unsupported`] and the caller falls back.

use std::io;

/// Encrypts `data` so only the current user on this machine can read it.
pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
    imp::run(data, true)
}

/// Decrypts data from [`protect`].
pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
    imp::run(data, false)
}

/// Whether OS protection is available here.
pub fn available() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
mod imp {
    use std::io;

    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    pub(super) fn run(data: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
        let len = u32::try_from(data.len()).map_err(|_| io::Error::other("data too large"))?;
        let input = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` points to `len` readable bytes that outlive the
        // call (DPAPI does not write through `pbData` of the input); the
        // optional parameters are null, which the API allows; `output` is
        // a valid out-pointer that the API fills with a LocalAlloc buffer.
        let ok = unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if output.pbData.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: on success `output.pbData` points to `output.cbData`
        // bytes allocated by DPAPI; we copy them out and free the buffer
        // exactly once with LocalFree, as the API documents.
        let out = unsafe {
            let v = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData as HLOCAL);
            v
        };
        Ok(out)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    pub(super) fn run(_data: &[u8], _encrypt: bool) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no OS key protection on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(windows)]
    fn round_trip() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let sealed = super::protect(secret).unwrap();
        assert_ne!(&sealed[..], &secret[..]);
        assert_eq!(super::unprotect(&sealed).unwrap(), secret);
        assert!(super::unprotect(b"garbage").is_err());
    }
}
