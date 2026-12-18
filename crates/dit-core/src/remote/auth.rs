//! Signing in with the OAuth device grant (RFC 8628), keeping the token, and signing out.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::{Client, Instance, Remote, RemoteError, Token, UserConfig, forget_machine_id};

/// The client id the remote knows dit by.
const CLIENT_ID: &str = "dit";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// What a `slow_down` answer adds to the polling interval, for that poll and every later one (RFC 8628 §3.5).
const SLOW_DOWN: Duration = Duration::from_secs(5);

/// Keeps one session token per remote. A store is shared across threads: the app holds one for every command it
/// runs for the cli.
pub trait TokenStore: Send + Sync {
    fn get(&self, instance: &Instance) -> Result<Option<Token>, RemoteError>;
    fn set(&self, instance: &Instance, token: &Token) -> Result<(), RemoteError>;
    /// Removes the remote's token; there being none is not an error.
    fn delete(&self, instance: &Instance) -> Result<(), RemoteError>;

    /// Reads a named secret outside any remote (such as an LLM API key).
    fn get_named(&self, _name: &str) -> Result<Option<Token>, RemoteError> {
        Ok(None)
    }

    /// Stores a named secret outside any remote.
    fn set_named(&self, _name: &str, _token: &Token) -> Result<(), RemoteError> {
        Err(RemoteError::NoKeyring)
    }

    /// Removes a named secret; there being none is not an error.
    fn delete_named(&self, _name: &str) -> Result<(), RemoteError> {
        Ok(())
    }
}

/// The platform's token store under the default `"dit"` keyring service: the login Keychain on macOS,
/// Windows Credential Manager on Windows, and Secret Service (with kernel keyutils fallback) on Linux.
pub fn system_tokens() -> Result<Box<dyn TokenStore>, RemoteError> {
    system_tokens_for("dit")
}

/// The platform's token store under an explicit keyring `service` name (e.g. `"dit.dev"` for dev builds).
pub fn system_tokens_for(service: &str) -> Result<Box<dyn TokenStore>, RemoteError> {
    #[cfg(target_os = "macos")]
    return Ok(Box::new(super::keychain::open(service)?));
    #[cfg(target_os = "windows")]
    return Ok(Box::new(super::keyring_windows::open(service)?));
    #[cfg(target_os = "linux")]
    return Ok(Box::new(super::keyring_linux::open(service)?));
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = service;
        Err(RemoteError::NoKeyring)
    }
}

/// A [`TokenStore`] backed by any [`keyring_core::api::CredentialStore`] under a chosen service name.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(super) struct KeyringTokenStore {
    store: std::sync::Arc<keyring_core::api::CredentialStore>,
    service: String,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl KeyringTokenStore {
    pub(super) fn new(
        store: std::sync::Arc<keyring_core::api::CredentialStore>,
        service: &str,
    ) -> Self {
        KeyringTokenStore {
            store,
            service: service.to_string(),
        }
    }

    fn entry(&self, account: &str) -> Result<keyring_core::Entry, RemoteError> {
        self.store
            .build(&self.service, account, None)
            .map_err(keyring_error)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl TokenStore for KeyringTokenStore {
    fn get(&self, instance: &Instance) -> Result<Option<Token>, RemoteError> {
        self.get_named(instance.url())
    }

    fn set(&self, instance: &Instance, token: &Token) -> Result<(), RemoteError> {
        self.set_named(instance.url(), token)
    }

    fn delete(&self, instance: &Instance) -> Result<(), RemoteError> {
        self.delete_named(instance.url())
    }

    fn get_named(&self, name: &str) -> Result<Option<Token>, RemoteError> {
        match self.entry(name)?.get_password() {
            Ok(secret) => Ok(Some(Token::new(secret))),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(error) => Err(keyring_error(error)),
        }
    }

    fn set_named(&self, name: &str, token: &Token) -> Result<(), RemoteError> {
        self.entry(name)?
            .set_password(token.secret())
            .map_err(keyring_error)
    }

    fn delete_named(&self, name: &str) -> Result<(), RemoteError> {
        match self.entry(name)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(keyring_error(error)),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(super) fn keyring_error(error: keyring_core::Error) -> RemoteError {
    RemoteError::Keyring(match error {
        // Both carry the stored secret's bytes, which no message may show.
        keyring_core::Error::BadEncoding(_) | keyring_core::Error::BadDataFormat(..) => {
            "the stored token is unreadable".to_string()
        }
        other => other.to_string(),
    })
}

/// Time for the polling loop, so a test can run it without waiting.
pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// A code the remote issued for this machine: what the person confirms in the browser, and where.
#[derive(Deserialize)]
pub struct DeviceCode {
    device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    /// `verification_uri` with the code filled in.
    pub verification_uri_complete: String,
    /// Seconds until the code expires.
    pub expires_in: u64,
    /// Seconds to wait between polls.
    #[serde(default = "default_interval")]
    pub interval: u64,
}

/// RFC 8628's interval when the remote names none.
fn default_interval() -> u64 {
    5
}

/// The person a session belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUser {
    pub id: String,
    pub name: String,
    pub email: String,
}

/// A machine signed in to a remote, and who it is signed in as.
#[derive(Debug, Serialize)]
pub struct SignedIn {
    pub instance: Instance,
    pub machine: String,
    pub user: SessionUser,
}

/// What logging out did.
#[derive(Debug, Serialize)]
pub struct Logout {
    /// The remote signed out of; `None` when there was no sign-in to end.
    pub instance: Option<Instance>,
    /// Why the remote did not end the session, when it did not. The token is gone from this machine either way.
    #[serde(skip)]
    pub server_error: Option<RemoteError>,
}

/// Signs this machine in to `remote_url`, else to the remote the config at `config_path` names. `on_code` shows the
/// person the code and where to confirm it; the remote is then polled until they approve or deny it or it
/// expires. The token goes to `tokens`, the remote to the config; the config's machine name stays as it was, so
/// only a name someone configured is ever in it. The machine's id is made at the first sign-in and saved with the
/// remote, sent with every request. A session this sign-in replaces is ended on the remote; when that cannot be done
/// `on_previous_session_error` is told why as soon as it is known, whatever the rest of the login comes to.
pub fn login(
    config_path: &Path,
    tokens: &dyn TokenStore,
    clock: &dyn Clock,
    instance: Option<&str>,
    on_code: impl FnOnce(&DeviceCode),
    on_previous_session_error: impl FnOnce(&RemoteError),
) -> Result<SignedIn, RemoteError> {
    let mut config = UserConfig::load(config_path)?;
    let machine_id = config.ensure_machine_id(config_path)?;
    let instance = match instance {
        Some(text) => Instance::parse(text)?,
        None => config.instance.clone().ok_or(RemoteError::NoInstance)?,
    };
    let machine = config.machine();
    let client = Client::new(instance.clone(), machine.clone()).with_machine_id(Some(machine_id));
    let code = request_code(&client)?;
    on_code(&code);
    let token = poll_token(&client, &code, clock)?;
    let previous = tokens.get(&instance);
    if let Err(error) = tokens.set(&instance, &token) {
        // The new session has no token to be found by; ending it leaves the remote as it was.
        sign_out(&Remote::new(client, token));
        return Err(error);
    }
    if let Some(error) = end_previous_session(previous, &instance, &machine) {
        on_previous_session_error(&error);
    }
    // The user is asked for before the config is saved: a token the remote does not know is removed again and
    // leaves the config as it was, while a network failure keeps the sign-in.
    let remote = Remote::new(client, token);
    let user = session(&remote);
    if let Err(error @ RemoteError::SignedOut { .. }) = user {
        tokens.delete(&instance)?;
        return Err(error);
    }
    config.instance = Some(instance.clone());
    config.save(config_path)?;
    let user = user?;
    Ok(SignedIn {
        instance,
        machine,
        user,
    })
}

/// Signs the session out that the token `previous`, read from the store for `instance` before a new sign-in replaced
/// it, belongs to, so it does not stay open on the remote. Why it could not be done is returned, not raised: the
/// new sign-in stands either way.
fn end_previous_session(
    previous: Result<Option<Token>, RemoteError>,
    instance: &Instance,
    machine: &str,
) -> Option<RemoteError> {
    match previous {
        Ok(Some(previous)) => sign_out(&Remote::new(
            Client::new(instance.clone(), machine.to_string()),
            previous,
        )),
        Ok(None) => None,
        Err(error) => Some(error),
    }
}

/// Posts the sign-out of `remote`'s session; the remote already not knowing the token is a success.
fn sign_out(remote: &Remote) -> Option<RemoteError> {
    match remote.post::<IgnoredAny>("/auth/sign-out", &serde_json::Map::new()) {
        Ok(_) | Err(RemoteError::SignedOut { .. }) => None,
        Err(error) => Some(error),
    }
}

/// Who this machine is signed in as, asked of the remote.
pub fn whoami(config_path: &Path, tokens: &dyn TokenStore) -> Result<SignedIn, RemoteError> {
    let remote = Remote::open(&UserConfig::load(config_path)?, tokens)?;
    let user = session(&remote)?;
    Ok(SignedIn {
        instance: remote.client().instance().clone(),
        machine: remote.client().machine().to_string(),
        user,
    })
}

/// Ends this machine's session on the remote, then removes its token and its machine id, whether or not the remote
/// could be told. The remote stays in the config, so `login` with no address signs in to it again.
pub fn logout(config_path: &Path, tokens: &dyn TokenStore) -> Result<Logout, RemoteError> {
    let remote = match Remote::open(&UserConfig::load(config_path)?, tokens) {
        Ok(remote) => remote,
        Err(RemoteError::NoInstance | RemoteError::NotSignedIn { .. }) => {
            return Ok(Logout {
                instance: None,
                server_error: None,
            });
        }
        Err(error) => return Err(error),
    };
    let server_error = sign_out(&remote);
    let instance = remote.client().instance().clone();
    tokens.delete(&instance)?;
    forget_machine_id(config_path)?;
    Ok(Logout {
        instance: Some(instance),
        server_error,
    })
}

#[derive(Serialize)]
struct CodeRequest {
    client_id: &'static str,
}

#[derive(Serialize)]
struct TokenRequest<'a> {
    grant_type: &'static str,
    device_code: &'a str,
    client_id: &'static str,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
}

/// The body of a refused poll.
#[derive(Deserialize)]
struct GrantError {
    error: String,
}

#[derive(Deserialize)]
struct SessionReply {
    user: SessionUser,
}

fn request_code(client: &Client) -> Result<DeviceCode, RemoteError> {
    let response = client.post(
        "/auth/device/code",
        None,
        &CodeRequest {
            client_id: CLIENT_ID,
        },
    )?;
    client.read(response)
}

/// Polls for the token every `interval` seconds, five more after each `slow_down`, until the person approves or
/// denies the code or `expires_in` runs out.
fn poll_token(client: &Client, code: &DeviceCode, clock: &dyn Clock) -> Result<Token, RemoteError> {
    let deadline = clock.now() + Duration::from_secs(code.expires_in);
    let mut interval = Duration::from_secs(code.interval);
    let request = TokenRequest {
        grant_type: DEVICE_GRANT,
        device_code: &code.device_code,
        client_id: CLIENT_ID,
    };
    loop {
        clock.sleep(interval);
        if clock.now() >= deadline {
            return Err(RemoteError::Expired);
        }
        let response = client.post("/auth/device/token", None, &request)?;
        let status = response.status();
        if status.is_success() {
            let reply: TokenReply = client.json(response)?;
            return Ok(Token::new(reply.access_token));
        }
        if let Some(redirect) = client.redirect(&response) {
            return Err(redirect);
        }
        if status.as_u16() != 400 {
            return Err(client.unexpected(format!("HTTP {}", status.as_u16())));
        }
        let GrantError { error } = client.json(response)?;
        match error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += SLOW_DOWN,
            "access_denied" => return Err(RemoteError::Denied),
            "expired_token" => return Err(RemoteError::Expired),
            _ => return Err(client.unexpected(error)),
        }
    }
}

/// The session's user. The remote answers a token it does not know with `null` as well as with a 401.
fn session(remote: &Remote) -> Result<SessionUser, RemoteError> {
    match remote.get::<Option<SessionReply>>("/auth/get-session")? {
        Some(reply) => Ok(reply.user),
        None => Err(remote.signed_out()),
    }
}
