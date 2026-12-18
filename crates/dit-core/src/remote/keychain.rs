//! The macOS token store: the login Keychain, through `keyring-core`.

use apple_native_keyring_store::keychain::Store;

use super::RemoteError;
use super::auth::{KeyringTokenStore, keyring_error};

/// Opens one generic-password store per instance in the login Keychain under `service`.
pub(super) fn open(service: &str) -> Result<KeyringTokenStore, RemoteError> {
    let store = Store::new().map_err(keyring_error)?;
    Ok(KeyringTokenStore::new(store, service))
}
