//! The Linux token store: Secret Service over D-Bus (pure Rust `zbus`), falling back to kernel
//! `keyutils` when no Secret Service daemon is available (e.g. headless or SSH sessions).

use std::sync::Arc;

use keyring_core::api::CredentialStore;

use super::RemoteError;
use super::auth::{KeyringTokenStore, keyring_error};

/// Opens a Linux credential store under `service`, preferring Secret Service and falling back to
/// kernel `keyutils`.
pub(super) fn open(service: &str) -> Result<KeyringTokenStore, RemoteError> {
    let store: Arc<CredentialStore> = match zbus_secret_service_keyring_store::Store::new() {
        Ok(store) => store,
        Err(_) => linux_keyutils_keyring_store::Store::new().map_err(keyring_error)?,
    };
    Ok(KeyringTokenStore::new(store, service))
}
