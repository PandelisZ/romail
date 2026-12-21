//! Account and agent credentials in the current user's Windows Credential Manager.

use rumomail_core::backend::{OAuthTokens, TokenStore};
// The prefix Romail 0.2.x wrote its credentials under; kept (Windows has no
// per-app access lists, so nothing needs copying as on macOS).
use rumomail_core::config::LEGACY_KEYCHAIN_SERVICE as KEYCHAIN_SERVICE;
use rumomail_core::mcp::SecretStore;
use rumomail_core::{Error, Result};
use std::io;
use std::ptr;
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};

pub struct WindowsCredentialStore;

impl TokenStore for WindowsCredentialStore {
    fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
        read(&oauth_target(email)?)?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| Error::Invalid("stored OAuth tokens are invalid".into()))
            })
            .transpose()
    }

    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
        let bytes = serde_json::to_vec(tokens).map_err(Error::internal)?;
        write(&oauth_target(email)?, &bytes)
    }

    fn delete(&self, email: &str) -> Result<()> {
        delete(&oauth_target(email)?)
    }
}

impl SecretStore for WindowsCredentialStore {
    fn get(&self, name: &str) -> Result<Option<String>> {
        read(&target_name("secrets", name)?)?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| Error::Invalid("stored credential is not UTF-8".into()))
            })
            .transpose()
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        write(&target_name("secrets", name)?, value.as_bytes())
    }

    fn delete(&self, name: &str) -> Result<()> {
        delete(&target_name("secrets", name)?)
    }
}

fn oauth_target(email: &str) -> Result<Vec<u16>> {
    target_name("oauth", &email.trim().to_ascii_lowercase())
}

fn target_name(category: &str, name: &str) -> Result<Vec<u16>> {
    if name.contains('\0') {
        return Err(Error::Invalid("credential name contains a NUL".into()));
    }
    Ok(format!("{KEYCHAIN_SERVICE}/{category}/{name}")
        .encode_utf16()
        .chain([0])
        .collect())
}

fn read(target: &[u16]) -> Result<Option<Vec<u8>>> {
    let mut credential = ptr::null_mut();
    // SAFETY: target is NUL-terminated and the output points to writable storage.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Ok(None)
        } else {
            Err(credential_error("read", error))
        };
    }
    // SAFETY: CredReadW returned a credential with a blob of the stated size.
    // Copy it before releasing the API's allocation.
    let bytes = unsafe {
        let entry = &*credential;
        let bytes = if entry.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(entry.CredentialBlob, entry.CredentialBlobSize as usize)
                .to_vec()
        };
        CredFree(credential.cast());
        bytes
    };
    Ok(Some(bytes))
}

fn write(target: &[u16], value: &[u8]) -> Result<()> {
    if value.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        return Err(Error::Invalid(
            "credential exceeds the Windows Credential Manager size limit".into(),
        ));
    }
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_ptr().cast_mut(),
        CredentialBlobSize: value.len() as u32,
        CredentialBlob: value.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: CredWriteW reads the buffers synchronously. Both remain valid
    // throughout the call, and the target is NUL-terminated.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(credential_error("write", io::Error::last_os_error()));
    }
    Ok(())
}

fn delete(target: &[u16]) -> Result<()> {
    // SAFETY: target is a valid NUL-terminated string for the call.
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(credential_error("delete", error));
        }
    }
    Ok(())
}

fn credential_error(operation: &str, error: io::Error) -> Error {
    Error::Io(format!(
        "Windows Credential Manager {operation} failed: {error}"
    ))
}
