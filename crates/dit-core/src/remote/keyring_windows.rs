//! The Windows token store: Windows Credential Manager, through `keyring-core`.

use windows_native_keyring_store::Store;

use super::RemoteError;
use super::auth::{KeyringTokenStore, keyring_error};

/// Opens a Windows Credential Manager token store under `service`.
pub(super) fn open(service: &str) -> Result<KeyringTokenStore, RemoteError> {
    let store = Store::new().map_err(keyring_error)?;
    Ok(KeyringTokenStore::new(store, service))
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::super::{Instance, Token, TokenStore, system_tokens_for};

    /// Removes every entry written during the test even if an assertion unwinds.
    struct Cleanup<'a> {
        store: &'a dyn TokenStore,
        instance: &'a Instance,
        named: &'a str,
    }

    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.store.delete(self.instance);
            let _ = self.store.delete_named(self.named);
        }
    }

    #[test]
    fn windows_credential_manager_round_trips_and_deletes_tokens() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let service = format!("dit-test-{}-{nanos}", std::process::id());
        let store = system_tokens_for(&service).expect("Windows Credential Manager opens");
        let instance = Instance::parse("https://hub-test.invalid").unwrap();
        let named = "llm-api-key-test";
        let _cleanup = Cleanup {
            store: store.as_ref(),
            instance: &instance,
            named,
        };

        assert!(store.get(&instance).unwrap().is_none());
        store.delete(&instance).unwrap();

        store
            .set(&instance, &Token::new("first-secret".to_string()))
            .unwrap();
        assert_eq!(
            store.get(&instance).unwrap().unwrap().secret(),
            "first-secret"
        );

        store
            .set(&instance, &Token::new("updated-secret".to_string()))
            .unwrap();
        assert_eq!(
            store.get(&instance).unwrap().unwrap().secret(),
            "updated-secret"
        );

        store.delete(&instance).unwrap();
        assert!(store.get(&instance).unwrap().is_none());

        assert!(store.get_named(named).unwrap().is_none());
        store
            .set_named(named, &Token::new("named-secret".to_string()))
            .unwrap();
        assert_eq!(
            store.get_named(named).unwrap().unwrap().secret(),
            "named-secret"
        );
        store.delete_named(named).unwrap();
        assert!(store.get_named(named).unwrap().is_none());
    }
}
