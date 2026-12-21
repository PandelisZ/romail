//! [`FileSecretStore`]: a [`SecretStore`] in a JSON file with mode 0600.
//!
//! For tests and demo mode only (the passwords of the **mock** server, at
//! `Paths::secrets_file`). Real passwords only go to the Keychain store
//! from `rumomail-platform`.

use parking_lot::Mutex;
use rumomail_core::mcp::SecretStore;
use rumomail_core::{Error, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct FileSecretStore {
    path: PathBuf,
    // Serialises read-modify-write within this process.
    lock: Mutex<()>,
}

impl FileSecretStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FileSecretStore {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<BTreeMap<String, String>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| Error::Io("the secrets file is damaged".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(Error::Io(format!("reading the secrets file: {e}"))),
        }
    }

    fn write(&self, secrets: &BTreeMap<String, String>) -> Result<()> {
        use std::io::Write;
        let io = |e: std::io::Error| Error::Io(format!("writing the secrets file: {e}"));
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let tmp = self.path.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(io)?;
        #[cfg(unix)]
        {
            // `mode` only applies when the file is created.
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(io)?;
        }
        let json = serde_json::to_vec_pretty(secrets).map_err(Error::internal)?;
        file.write_all(&json).map_err(io)?;
        file.sync_all().map_err(io)?;
        std::fs::rename(&tmp, &self.path).map_err(io)
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, name: &str) -> Result<Option<String>> {
        let _guard = self.lock.lock();
        Ok(self.read()?.get(name).cloned())
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        let _guard = self.lock.lock();
        let mut secrets = self.read()?;
        secrets.insert(name.to_owned(), value.to_owned());
        self.write(&secrets)
    }

    fn delete(&self, name: &str) -> Result<()> {
        let _guard = self.lock.lock();
        let mut secrets = self.read()?;
        if secrets.remove(name).is_some() {
            self.write(&secrets)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_round_trip_in_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("secrets.json");
        let store = FileSecretStore::new(&path);
        assert_eq!(store.get("a").unwrap(), None);
        store.delete("a").unwrap();
        assert!(!path.exists(), "deleting nothing writes nothing");
        store.set("a", "one").unwrap();
        store.set("b", "two").unwrap();
        store.set("a", "three").unwrap();
        assert_eq!(store.get("a").unwrap().as_deref(), Some("three"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Another instance (the next launch) sees the same.
        let again = FileSecretStore::new(&path);
        assert_eq!(again.get("b").unwrap().as_deref(), Some("two"));
        again.delete("a").unwrap();
        assert_eq!(store.get("a").unwrap(), None);
        std::fs::write(&path, b"not json").unwrap();
        assert!(store.get("b").is_err());
    }
}
