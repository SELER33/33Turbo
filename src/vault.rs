//! Windows current-user DPAPI. Never fall back to cleartext on encryption failure.
use std::io;
const MAGIC: &[u8] = b"33Turbo-DPAPI-1\0";

#[cfg(windows)]
fn transform(input: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    use std::{ffi::c_void, ptr::null_mut};
    #[repr(C)]
    struct Blob {
        len: u32,
        ptr: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data: *const Blob,
            desc: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            out: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            data: *const Blob,
            desc: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            out: *mut Blob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(ptr: *mut c_void) -> *mut c_void;
    }
    let src = Blob {
        len: input
            .len()
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        ptr: input.as_ptr().cast_mut(),
    };
    let mut out = Blob {
        len: 0,
        ptr: null_mut(),
    };
    // SAFETY: DPAPI reads src for the duration of the call, allocates out using LocalAlloc.
    // CRYPTPROTECT_UI_FORBIDDEN only. No machine-wide access.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &src,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                1,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &src,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                1,
                &mut out,
            )
        };
        if ok == 0 || out.ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let data = std::slice::from_raw_parts(out.ptr, out.len as usize).to_vec();
        LocalFree(out.ptr.cast());
        Ok(data)
    }
}

pub(crate) fn seal(raw: &[u8]) -> io::Result<Vec<u8>> {
    #[cfg(windows)]
    {
        let protected = transform(raw, true)?;
        Ok([MAGIC, protected.as_slice()].concat())
    }
    #[cfg(not(windows))]
    {
        let _ = raw;
        Err(io::ErrorKind::Unsupported.into())
    }
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(data: &[u8]) -> Option<T> {
    if let Some(_protected) = data.strip_prefix(MAGIC) {
        #[cfg(windows)]
        {
            return serde_json::from_slice(&transform(_protected, false).ok()?).ok();
        }
        #[cfg(not(windows))]
        {
            return None;
        }
    }
    serde_json::from_slice(data).ok()
}
pub(crate) fn legacy(data: &[u8]) -> bool {
    !data.starts_with(MAGIC)
}
#[cfg(all(test, windows))]
#[test]
fn windows_vault_round_trip() {
    let raw = br#""secret-test-value""#;
    let sealed = seal(raw).unwrap();
    assert!(!sealed.windows(raw.len()).any(|w| w == raw));
    assert_eq!(decode::<String>(&sealed).unwrap(), "secret-test-value");
    assert!(decode::<String>(&sealed[..sealed.len() / 2]).is_none());
    assert_eq!(decode::<String>(raw).unwrap(), "secret-test-value");
}
