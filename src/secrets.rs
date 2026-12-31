//! Access tokens and passwords, kept in Windows Credential Manager under the server's id.
//! They are never written to the settings file, the history or the log.

use anyhow::{Context, Result};

const SERVICE: &str = "ntfy-tray";

pub trait SecretStore: Send + Sync {
    fn get(&self, server_id: &str) -> Result<Option<String>>;
    fn set(&self, server_id: &str, secret: &str) -> Result<()>;
    fn delete(&self, server_id: &str) -> Result<()>;
}

/// Call once at start-up, before any `CredentialStore` is used.
pub fn init_windows_store() -> Result<()> {
    let store = windows_native_keyring_store::Store::new().map_err(|e| anyhow::anyhow!("cannot open Windows Credential Manager: {e}"))?;
    keyring_core::set_default_store(store);
    Ok(())
}

#[derive(Default)]
pub struct CredentialStore;

impl CredentialStore {
    fn entry(server_id: &str) -> Result<keyring_core::Entry> {
        keyring_core::Entry::new(SERVICE, server_id).map_err(|e| anyhow::anyhow!("credential entry: {e}"))
    }
}

impl SecretStore for CredentialStore {
    fn get(&self, server_id: &str) -> Result<Option<String>> {
        match Self::entry(server_id)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("cannot read the saved sign-in: {e}")),
        }
    }

    fn set(&self, server_id: &str, secret: &str) -> Result<()> {
        Self::entry(server_id)?
            .set_password(secret)
            .map_err(|e| anyhow::anyhow!("cannot save the sign-in: {e}"))
            .context("Windows Credential Manager")
    }

    fn delete(&self, server_id: &str) -> Result<()> {
        match Self::entry(server_id)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("cannot remove the saved sign-in: {e}")),
        }
    }
}

/// For tests.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryStore(std::sync::Mutex<std::collections::HashMap<String, String>>);

#[cfg(test)]
impl SecretStore for MemoryStore {
    fn get(&self, id: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }
    fn set(&self, id: &str, secret: &str) -> Result<()> {
        self.0.lock().unwrap().insert(id.to_string(), secret.to_string());
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        self.0.lock().unwrap().remove(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_store_behaves_like_the_real_one() {
        let s = MemoryStore::default();
        assert_eq!(s.get("a").unwrap(), None);
        s.set("a", "secret").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("secret"));
        s.delete("a").unwrap();
        s.delete("a").unwrap();
        assert_eq!(s.get("a").unwrap(), None);
    }
}
