//! Windows DPAPI secret backend. Secrets are stored as DPAPI-protected ciphertext
//! (bound to the current user) and decrypted only at the point of use via
//! `CryptUnprotectData`. This is the production `SecretStore` the architecture calls
//! for; it uses raw `crypt32` FFI so it adds no dependencies.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::ptr;

use crate::{SecretError, SecretRef, SecretStore, SecretString};

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_descr: *const u16,
        p_entropy: *const DataBlob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        pp_descr: *mut *mut u16,
        p_entropy: *const DataBlob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(h: *mut c_void) -> *mut c_void;
}

fn run(
    input: &[u8],
    call: unsafe extern "system" fn(
        *const DataBlob,
        *mut *mut u16,
        *const DataBlob,
        *mut c_void,
        *mut c_void,
        u32,
        *mut DataBlob,
    ) -> i32,
) -> io::Result<Vec<u8>> {
    let in_blob = DataBlob {
        cb_data: input.len() as u32,
        pb_data: input.as_ptr() as *mut u8,
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    // SAFETY: in_blob points at `input` for the duration of the call; out_blob is
    // populated by the OS and freed with LocalFree below.
    let ok = unsafe {
        call(
            &in_blob,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) }.to_vec();
    unsafe { LocalFree(out_blob.pb_data as *mut c_void) };
    Ok(bytes)
}

/// Encrypt plaintext with DPAPI (current user). The result is opaque ciphertext safe to
/// persist in configuration.
pub fn protect(plaintext: &[u8]) -> io::Result<Vec<u8>> {
    // CryptProtectData has an extra `szDataDescr` (*const u16) parameter where
    // CryptUnprotectData has `ppszDataDescr` (*mut *mut u16); both are null here, so the
    // shared `run` signature (using *mut *mut u16) is ABI-compatible with a null arg.
    run(plaintext, unsafe {
        std::mem::transmute::<
            unsafe extern "system" fn(
                *const DataBlob,
                *const u16,
                *const DataBlob,
                *mut c_void,
                *mut c_void,
                u32,
                *mut DataBlob,
            ) -> i32,
            unsafe extern "system" fn(
                *const DataBlob,
                *mut *mut u16,
                *const DataBlob,
                *mut c_void,
                *mut c_void,
                u32,
                *mut DataBlob,
            ) -> i32,
        >(CryptProtectData)
    })
}

/// Decrypt DPAPI ciphertext produced by `protect` for the current user.
pub fn unprotect(ciphertext: &[u8]) -> io::Result<Vec<u8>> {
    run(ciphertext, CryptUnprotectData)
}

/// A `SecretStore` backed by DPAPI ciphertext held in memory (loaded from config).
#[derive(Default)]
pub struct DpapiSecretStore {
    protected: HashMap<String, Vec<u8>>,
}

impl DpapiSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store a secret as DPAPI ciphertext, encrypting the plaintext now.
    pub fn insert_plaintext(&mut self, id: impl Into<String>, plaintext: &str) -> io::Result<()> {
        let ciphertext = protect(plaintext.as_bytes())?;
        self.protected.insert(id.into(), ciphertext);
        Ok(())
    }

    /// Store already-protected ciphertext (e.g. read from a config file).
    pub fn insert_ciphertext(&mut self, id: impl Into<String>, ciphertext: Vec<u8>) {
        self.protected.insert(id.into(), ciphertext);
    }
}

impl SecretStore for DpapiSecretStore {
    fn resolve(&self, secret: &SecretRef) -> Result<SecretString, SecretError> {
        let ciphertext = self
            .protected
            .get(secret.id())
            .ok_or_else(|| SecretError::NotFound(secret.id().to_owned()))?;
        let plaintext = unprotect(ciphertext)
            .map_err(|_| SecretError::DecryptFailed(secret.id().to_owned()))?;
        String::from_utf8(plaintext)
            .map(SecretString::new)
            .map_err(|_| SecretError::DecryptFailed(secret.id().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_unprotect_round_trips() {
        let ciphertext = protect(b"sk-live-abc123").unwrap();
        assert_ne!(ciphertext, b"sk-live-abc123");
        assert_eq!(unprotect(&ciphertext).unwrap(), b"sk-live-abc123");
    }

    #[test]
    fn store_resolves_protected_secret() {
        let mut store = DpapiSecretStore::new();
        store
            .insert_plaintext("OPENAI_API_KEY", "sk-live-xyz")
            .unwrap();
        let resolved = store.resolve(&SecretRef::new("OPENAI_API_KEY")).unwrap();
        assert_eq!(resolved.expose(), "sk-live-xyz");
    }

    #[test]
    fn missing_secret_is_not_found() {
        let store = DpapiSecretStore::new();
        assert_eq!(
            store.resolve(&SecretRef::new("MISSING")),
            Err(SecretError::NotFound("MISSING".into()))
        );
    }
}
