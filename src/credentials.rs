//! Windows DPAPI-backed credential storage.
//!
//! Credentials are never stored by default. Both the account name and password are
//! encrypted for the current Windows user; Steam Guard codes are intentionally not
//! part of this module.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("credential I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("credential file is corrupt: {0}")]
    Format(String),
    #[error("credential ciphertext is corrupt: {0}")]
    Ciphertext(String),
    #[error("credential username exceeds the DPAPI blob limit: {0} bytes")]
    UsernameTooLarge(usize),
    #[error("credential password exceeds the DPAPI blob limit: {0} bytes")]
    PasswordTooLarge(usize),
    #[cfg(windows)]
    #[error("DPAPI operation failed with status 0x{0:08X}")]
    Dpapi(u32),
    #[cfg(not(windows))]
    #[error("DPAPI credential storage is available only on Windows")]
    UnsupportedPlatform,
    #[error("no saved credentials exist")]
    NotFound,
}

/// What, if anything, should be persisted. Entries are written with
/// `snake_case` names; the Rust variant spelling is accepted on read so a file
/// produced by an older/alternate writer still reaches the DPAPI decode step
/// (and therefore reports an explicit ciphertext error) instead of a generic
/// JSON format error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSaveMode {
    /// Remove any previously saved credentials.
    #[default]
    None,
    /// Persist only the encrypted account name.
    #[serde(alias = "UsernameOnly")]
    UsernameOnly,
    /// Persist the encrypted account name and password.
    #[serde(alias = "UsernameAndPassword")]
    UsernameAndPassword,
}

/// Decrypted login material. Callers must avoid putting the password into logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredCredentials {
    schema_version: u32,
    save_mode: CredentialSaveMode,
    encrypted_username: String,
    encrypted_password: String,
}

impl StoredCredentials {
    fn decode(&self) -> Result<Credentials, CredentialError> {
        if self.schema_version != 1 {
            return Err(CredentialError::Format(format!(
                "unsupported credential schema {}",
                self.schema_version
            )));
        }
        let username = decrypt_hex(&self.encrypted_username)?;
        let password = if self.save_mode == CredentialSaveMode::UsernameOnly {
            String::new()
        } else {
            decrypt_hex(&self.encrypted_password)?
        };
        Ok(Credentials { username, password })
    }
}

/// A credential file belonging to one application data directory.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// Create a store. Construction performs no I/O and saves no account.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("credentials.bin"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return whether credentials are currently persisted.
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// Load and decrypt credentials. A missing file is not an error.
    pub fn load(&self) -> Result<Option<Credentials>, CredentialError> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let stored: StoredCredentials = serde_json::from_slice(&bytes)
                    .map_err(|error| CredentialError::Format(error.to_string()))?;
                stored.decode().map(Some)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Save credentials according to `mode`. [`CredentialSaveMode::None`] deletes
    /// the credential file, including when it is already absent.
    pub fn save(
        &self,
        mode: CredentialSaveMode,
        credentials: &Credentials,
    ) -> Result<(), CredentialError> {
        if mode == CredentialSaveMode::None {
            return self.delete();
        }
        validate_plaintext(&credentials.username, &credentials.password, mode)?;
        let stored = StoredCredentials {
            schema_version: 1,
            save_mode: mode,
            encrypted_username: encrypt_hex(credentials.username.as_bytes())?,
            encrypted_password: if mode == CredentialSaveMode::UsernameOnly {
                String::new()
            } else {
                encrypt_hex(credentials.password.as_bytes())?
            },
        };
        let bytes = serde_json::to_vec_pretty(&stored)
            .map_err(|error| CredentialError::Format(error.to_string()))?;
        write_atomically(&self.path, &bytes)
    }

    /// Delete saved credentials. Calling this repeatedly is safe.
    pub fn delete(&self) -> Result<(), CredentialError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn validate_plaintext(
    username: &str,
    password: &str,
    mode: CredentialSaveMode,
) -> Result<(), CredentialError> {
    if username.is_empty() {
        return Err(CredentialError::Format("username is empty".into()));
    }
    if username.len() > u32::MAX as usize {
        return Err(CredentialError::UsernameTooLarge(username.len()));
    }
    if mode == CredentialSaveMode::UsernameAndPassword && password.len() > u32::MAX as usize {
        return Err(CredentialError::PasswordTooLarge(password.len()));
    }
    Ok(())
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), CredentialError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A credential store is always a regular file. `fs::rename` would happily
    // move a directory (or a symlink) at the destination aside on Windows and
    // then publish the new file, silently destroying the occupant and reporting
    // success. Refuse before any filesystem mutation instead: the caller gets an
    // explicit I/O error and the destination keeps whatever it holds.
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(CredentialError::Io(io::Error::other(format!(
                "refusing to replace a non-file credential destination: {}",
                path.display()
            ))));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let nonce = uuid::Uuid::new_v4();
    let temporary = path.with_extension(format!("{}.tmp", nonce));
    let backup = path.with_extension(format!("{}.old", nonce));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(windows)]
        if let Err(error) = restrict_current_user_acl(&temporary) {
            // DPAPI already binds the payload to the current user; a restrictive
            // DACL is defence in depth, so a policy that forbids changing it must
            // not make credential saving impossible.
            tracing::warn!(path = %temporary.display(), %error, "could not restrict credential ACL");
        }
        drop(file);
        match fs::rename(path, &backup) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::rename(&backup, path);
            return Err(error);
        }
        let _ = fs::remove_file(&backup);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        if !backup.exists() || path.exists() {
            let _ = fs::remove_file(&backup);
        }
    }
    result.map_err(Into::into)
}

/// Heap buffer whose bytes are overwritten before release, so plaintext
/// credential copies do not linger after the call that produced them.
struct SensitiveBytes(Vec<u8>);

impl SensitiveBytes {
    fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn into_vec(mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for SensitiveBytes {
    fn drop(&mut self) {
        // Volatile writes ensure plaintext copies are erased before release.
        for byte in &mut self.0 {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(windows)]
fn restrict_current_user_acl(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{
        SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };
    let sddl: Vec<u16> = std::ffi::OsStr::new("D:P(A;;FA;;;OW)")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut descriptor = std::ptr::null_mut();
    // SDDL owner-rights SID grants the file's owner full control; P prevents
    // inherited permissive ACEs from the portable parent directory.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    let error = io::Error::last_os_error();
    unsafe {
        LocalFree(descriptor.cast());
    }
    if result == 0 {
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>, CredentialError> {
    use std::ptr::addr_of;
    use windows_sys::Win32::Foundation::LocalFree;
    // CRYPTPROTECT_UI_FORBIDDEN is not exported by windows-sys 0.61.
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };

    // Additional entropy binds this ciphertext to this application's schema. The
    // DPAPI user binding still comes from the current user's cryptographic profile.
    const ENTROPY: &[u8] = b"Steamserver-Downloader/credentials/v1";
    // DPAPI's description parameter is a NUL-terminated UTF-16 string.
    let description_text: Vec<u16> = "Steamserver-Downloader credentials"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut input = SensitiveBytes::new(data.to_vec());
    let mut entropy = ENTROPY.to_vec();
    let mut description_out: *mut u16 = std::ptr::null_mut();
    let mut output = CRYPT_INTEGER_BLOB::default();
    let input_blob = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_slice().as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_mut_ptr(),
    };
    // SAFETY: all blobs remain alive for the call. DPAPI-owned output is copied
    // and released exactly once below, including on failure.
    let (status, error) = unsafe {
        let status = if protect {
            CryptProtectData(
                addr_of!(input_blob).cast(),
                description_text.as_ptr(),
                addr_of!(entropy_blob).cast(),
                std::ptr::null(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                addr_of!(input_blob).cast(),
                &mut description_out,
                addr_of!(entropy_blob).cast(),
                std::ptr::null(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        (status, windows_sys::Win32::Foundation::GetLastError())
    };
    let result = if status == 0 {
        Err(CredentialError::Dpapi(error))
    } else if output.cbData == 0 {
        Ok(Vec::new())
    } else {
        // SAFETY: cbData bytes were allocated by CryptProtectData/CryptUnprotectData.
        let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
        Ok(bytes.to_vec())
    };
    entropy.fill(0);
    if !output.pbData.is_null() {
        // SAFETY: DPAPI allocates the result with LocalAlloc. windows-sys 0.61
        // models LocalFree as taking an HLOCAL (`*mut c_void`).
        unsafe {
            LocalFree(output.pbData.cast());
        }
    }
    if !description_out.is_null() {
        // SAFETY: CryptUnprotectData allocates the optional description with LocalAlloc.
        unsafe {
            LocalFree(description_out.cast());
        }
    }
    result
}

#[cfg(windows)]
fn encrypt_hex(plaintext: &[u8]) -> Result<String, CredentialError> {
    Ok(hex_encode(&dpapi(plaintext, true)?))
}

#[cfg(windows)]
fn decrypt_hex(ciphertext: &str) -> Result<String, CredentialError> {
    let bytes = SensitiveBytes::new(hex_decode(ciphertext)?);
    let plaintext = dpapi(bytes.as_slice(), false)?;
    let plaintext = SensitiveBytes::new(plaintext);
    let value = String::from_utf8(plaintext.into_vec())
        .map_err(|error| CredentialError::Ciphertext(format!("invalid UTF-8: {error}")))?;
    Ok(value)
}

#[cfg(not(windows))]
fn encrypt_hex(_plaintext: &[u8]) -> Result<String, CredentialError> {
    Err(CredentialError::UnsupportedPlatform)
}

#[cfg(not(windows))]
fn decrypt_hex(_ciphertext: &str) -> Result<String, CredentialError> {
    Err(CredentialError::UnsupportedPlatform)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}

fn hex_decode(text: &str) -> Result<Vec<u8>, CredentialError> {
    if text.len() % 2 != 0 {
        return Err(CredentialError::Ciphertext(
            "odd-length hexadecimal ciphertext".into(),
        ));
    }
    let nibble = |byte: u8| -> Result<u8, CredentialError> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err(CredentialError::Ciphertext(
                "invalid hexadecimal byte".into(),
            )),
        }
    };
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok((nibble(pair[0])? << 4) | nibble(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "steamserver-credentials-test-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn hex_round_trip_and_rejects_invalid_input() {
        assert_eq!(hex_encode(&[0, 1, 15, 16, 255]), "00010f10ff");
        assert_eq!(hex_decode("00010F10ff").unwrap(), vec![0, 1, 15, 16, 255]);
        assert!(hex_decode("0").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn default_mode_deletes_and_missing_file_is_none() {
        let dir = TestDir::new();
        let store = CredentialStore::new(&dir.0);
        assert_eq!(store.load().unwrap(), None);
        store.delete().unwrap();
        assert!(!store.exists());
        fs::write(store.path(), b"old data").unwrap();
        store
            .save(
                CredentialSaveMode::None,
                &Credentials::new("ignored", "ignored"),
            )
            .unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn atomic_write_refuses_to_destroy_a_directory_destination() {
        // Reason for the deviation from "make the final rename fail": on both
        // Windows and Unix `fs::rename` happily moves a directory aside, so a
        // directory at the destination never reaches the rename-failure branch;
        // the writer would publish over it and report success. The security
        // property the original scenario wanted (no data loss when the write
        // cannot be published) is asserted directly: the writer refuses up front
        // and leaves the occupant untouched.
        let dir = TestDir::new();
        let destination = dir.0.join("credentials.bin");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep.bin"), b"previous").unwrap();
        let error = write_atomically(&destination, b"replacement").unwrap_err();
        assert!(destination.is_dir());
        assert_eq!(fs::read(destination.join("keep.bin")).unwrap(), b"previous");
        // No temporary or backup artefacts are left behind.
        assert_eq!(dir.0.read_dir().unwrap().count(), 1);
        assert!(matches!(error, CredentialError::Io(_)));
    }

    #[test]
    fn debug_output_redacts_password() {
        let credentials = Credentials::new("account", "super-secret");
        let debug = format!("{credentials:?}");
        assert!(debug.contains("account"));
        assert!(!debug.contains("super-secret"));
    }

    #[test]
    fn validates_empty_username_without_writing() {
        let dir = TestDir::new();
        let store = CredentialStore::new(&dir.0);
        assert!(matches!(
            store.save(
                CredentialSaveMode::UsernameOnly,
                &Credentials::new("", "secret")
            ),
            Err(CredentialError::Format(_))
        ));
        assert!(!store.exists());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trip_saves_no_plaintext_and_password_mode_is_optional() {
        let dir = TestDir::new();
        let store = CredentialStore::new(&dir.0);
        let credentials = Credentials::new("account-name", "super-secret-password");
        store
            .save(CredentialSaveMode::UsernameAndPassword, &credentials)
            .unwrap();
        let bytes = fs::read(store.path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(&credentials.username));
        assert!(!text.contains(&credentials.password));
        assert_eq!(store.load().unwrap(), Some(credentials.clone()));

        store
            .save(CredentialSaveMode::UsernameOnly, &credentials)
            .unwrap();
        assert_eq!(
            store.load().unwrap(),
            Some(Credentials::new("account-name", ""))
        );
        store.delete().unwrap();
        assert_eq!(store.load().unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn corrupt_file_returns_explicit_error() {
        let dir = TestDir::new();
        let store = CredentialStore::new(&dir.0);
        fs::write(store.path(), b"not json").unwrap();
        assert!(matches!(store.load(), Err(CredentialError::Format(_))));
        fs::write(
            store.path(),
            br#"{"schema_version":1,"save_mode":"UsernameOnly","encrypted_username":"00","encrypted_password":""}"#,
        )
        .unwrap();
        assert!(matches!(store.load(), Err(CredentialError::Dpapi(_))));
    }
}
