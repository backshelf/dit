//! Black-box HTTP client for `dit-conformance`.
//!
//! Speaks directly to any hub implementing the protocol documented in
//! `docs/protocol.md`, sending `X-Dit-Protocol-Version: 1`,
//! `Authorization: Bearer <token>`, `X-Device-Name`, and `X-Machine-Id`.

use std::sync::Arc;
use std::time::Duration;

use dit_core::remote::{Instance, tls_provider};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};

/// Error code returned by Wave 0 hubs when `X-Machine-Id` has not yet been registered.
const NOT_REGISTERED_CODE: &str = "machine_not_registered";

/// Protocol version advertised by `dit-conformance`.
pub const PROTOCOL_VERSION: &str = "1";

const PROTOCOL_VERSION_HEADER: &str = "X-Dit-Protocol-Version";
const DEVICE_NAME_HEADER: &str = "X-Device-Name";
const MACHINE_ID_HEADER: &str = "X-Machine-Id";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: u64 = 128 * 1024 * 1024;

/// Structured error body expected from conforming hubs on non-2xx responses.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEnvelope {
    pub error: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub details: Option<serde_json::Value>,
    #[serde(default)]
    pub request_id: Option<String>,
}

/// Raw HTTP response captured for exact status/header/body assertions.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub protocol_version: Option<String>,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.body).map_err(|err| {
            format!(
                "invalid JSON (HTTP {}): {err}; body: {}",
                self.status,
                self.body_preview()
            )
        })
    }

    pub fn error_envelope(&self) -> Result<ErrorEnvelope, String> {
        let env: ErrorEnvelope = self.json()?;
        if env.error.trim().is_empty() {
            return Err(format!(
                "HTTP {} error envelope had empty `error` message",
                self.status
            ));
        }
        Ok(env)
    }

    pub fn body_preview(&self) -> String {
        let text = String::from_utf8_lossy(&self.body);
        if text.len() > 300 {
            format!("{}...", &text[..300])
        } else {
            text.into_owned()
        }
    }

    /// Asserts that `X-Dit-Protocol-Version` equals `1`. When `require_present` is `true`
    /// (all generic `/api/dit/v1/*` hub routes), a missing header is also rejected.
    pub fn check_protocol_header(&self, require_present: bool) -> Result<(), String> {
        match &self.protocol_version {
            Some(version) if version.trim() == PROTOCOL_VERSION => Ok(()),
            Some(version) => Err(format!(
                "hub echoed unsupported {PROTOCOL_VERSION_HEADER}: {version:?} (expected {PROTOCOL_VERSION:?})"
            )),
            None if require_present => Err(format!(
                "hub omitted required {PROTOCOL_VERSION_HEADER} response header (expected {PROTOCOL_VERSION:?})"
            )),
            None => Ok(()),
        }
    }
}

/// HTTP client configured for one conformance run.
#[derive(Clone)]
pub struct HubClient {
    agent: Agent,
    origin: String,
    api_prefix: String,
    token: String,
    machine_name: String,
    machine_id: String,
}

impl HubClient {
    pub fn new(
        hub_url: &str,
        api_prefix: &str,
        token: String,
        machine_name: String,
        machine_id: String,
    ) -> Result<Self, String> {
        let instance = Instance::parse(hub_url)
            .map_err(|err| format!("invalid hub URL `{hub_url}`: {err}"))?;
        let trimmed_prefix = api_prefix.trim().trim_end_matches('/');
        let normalized_prefix = if trimmed_prefix.is_empty() {
            String::new()
        } else if trimmed_prefix.starts_with('/') {
            trimmed_prefix.to_string()
        } else {
            format!("/{trimmed_prefix}")
        };

        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(tls_provider()))
            .build();
        let agent = Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build()
            .new_agent();

        Ok(Self {
            agent,
            origin: instance.url().to_string(),
            api_prefix: normalized_prefix,
            token,
            machine_name,
            machine_id,
        })
    }

    pub fn machine_name(&self) -> &str {
        &self.machine_name
    }

    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    fn url(&self, path: &str) -> String {
        let suffix = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        format!("{}{}{}", self.origin, self.api_prefix, suffix)
    }

    /// URL for optional host-specific bootstrap/machine routes mounted at `/api`
    /// outside the generic `/api/dit/v1` hub prefix (e.g. project repo bootstrap & machine registration).
    fn host_url(&self, path: &str) -> String {
        let suffix = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        format!("{}/api{}", self.origin, suffix)
    }

    /// Sends a raw GET without `Authorization` (for testing 401 enforcement).
    pub fn get_unauthenticated(&self, path: &str) -> Result<RawResponse, String> {
        let response = self
            .agent
            .get(self.url(path))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .call()
            .map_err(|err| format!("GET {path} (unauthenticated): {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(true)?;
        Ok(raw)
    }

    /// Sends an authenticated GET with an explicit `X-Dit-Protocol-Version` header
    /// (used to verify unsupported protocol versions are rejected with 426/400).
    pub fn get_with_protocol_version(
        &self,
        path: &str,
        version: &str,
    ) -> Result<RawResponse, String> {
        let response = self
            .agent
            .get(self.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, version)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .call()
            .map_err(|err| format!("GET {path} (protocol {version}): {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(true)?;
        Ok(raw)
    }

    /// GET against a host-specific `/api` route (e.g. `/me/projects`).
    pub fn get_host(&self, path: &str) -> Result<RawResponse, String> {
        let response = self
            .agent
            .get(self.host_url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .call()
            .map_err(|err| format!("GET /api{path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(false)?;
        Ok(raw)
    }

    /// POST JSON against a host-specific `/api` route (e.g. `/projects/:id/repos`).
    pub fn post_host_json<B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<RawResponse, String> {
        let bytes =
            serde_json::to_vec(body).map_err(|err| format!("serialize POST /api{path}: {err}"))?;
        let response = self
            .agent
            .post(self.host_url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .header("Content-Type", "application/json")
            .send(&bytes)
            .map_err(|err| format!("POST /api{path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(false)?;
        Ok(raw)
    }

    /// PUT JSON against a host-specific `/api` route (e.g. `/machines/:id`).
    pub fn put_host_json_once<B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<RawResponse, String> {
        let bytes =
            serde_json::to_vec(body).map_err(|err| format!("serialize PUT /api{path}: {err}"))?;
        let response = self
            .agent
            .put(self.host_url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .header("Content-Type", "application/json")
            .send(&bytes)
            .map_err(|err| format!("PUT /api{path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(false)?;
        Ok(raw)
    }

    pub fn get(&self, path: &str) -> Result<RawResponse, String> {
        self.with_machine_registration(|| self.get_once(path))
    }

    pub fn delete(&self, path: &str) -> Result<RawResponse, String> {
        self.with_machine_registration(|| self.delete_once(path))
    }

    pub fn post_json<B: Serialize>(&self, path: &str, body: &B) -> Result<RawResponse, String> {
        let bytes =
            serde_json::to_vec(body).map_err(|err| format!("serialize POST {path}: {err}"))?;
        self.with_machine_registration(|| {
            self.send_once(
                "POST",
                path,
                "application/json",
                &bytes,
                self.agent.post(self.url(path)),
            )
        })
    }

    pub fn patch_json<B: Serialize>(&self, path: &str, body: &B) -> Result<RawResponse, String> {
        let bytes =
            serde_json::to_vec(body).map_err(|err| format!("serialize PATCH {path}: {err}"))?;
        self.with_machine_registration(|| {
            self.send_once(
                "PATCH",
                path,
                "application/json",
                &bytes,
                self.agent.patch(self.url(path)),
            )
        })
    }

    pub fn put_json_once<B: Serialize>(&self, path: &str, body: &B) -> Result<RawResponse, String> {
        let bytes =
            serde_json::to_vec(body).map_err(|err| format!("serialize PUT {path}: {err}"))?;
        self.send_once(
            "PUT",
            path,
            "application/json",
            &bytes,
            self.agent.put(self.url(path)),
        )
    }

    pub fn post_bytes(&self, path: &str, bytes: &[u8]) -> Result<RawResponse, String> {
        self.with_machine_registration(|| {
            self.send_once(
                "POST",
                path,
                "application/octet-stream",
                bytes,
                self.agent.post(self.url(path)),
            )
        })
    }

    fn get_once(&self, path: &str) -> Result<RawResponse, String> {
        let response = self
            .agent
            .get(self.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .call()
            .map_err(|err| format!("GET {path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(true)?;
        Ok(raw)
    }

    fn delete_once(&self, path: &str) -> Result<RawResponse, String> {
        let response = self
            .agent
            .delete(self.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .call()
            .map_err(|err| format!("DELETE {path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(true)?;
        Ok(raw)
    }

    fn send_once(
        &self,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: &[u8],
        builder: ureq::RequestBuilder<ureq::typestate::WithBody>,
    ) -> Result<RawResponse, String> {
        let response = builder
            .header("Authorization", format!("Bearer {}", self.token))
            .header(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION)
            .header(DEVICE_NAME_HEADER, &self.machine_name)
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .header("Content-Type", content_type)
            .send(bytes)
            .map_err(|err| format!("{method} {path}: {err}"))?;
        let raw = read_raw(response)?;
        raw.check_protocol_header(true)?;
        Ok(raw)
    }

    /// Executes `call`; if a hub answers `409 machine_not_registered`,
    /// registers this conformance runner's ephemeral machine ID once via
    /// `PUT /machines/:id` and retries the request once.
    fn with_machine_registration(
        &self,
        call: impl Fn() -> Result<RawResponse, String>,
    ) -> Result<RawResponse, String> {
        let first = call()?;
        if first.status == 409
            && let Ok(env) = first.error_envelope()
            && env.code.as_deref() == Some(NOT_REGISTERED_CODE)
        {
            self.register_machine()?;
            return call();
        }
        Ok(first)
    }

    fn register_machine(&self) -> Result<(), String> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Beat<'a> {
            name: &'a str,
            platform: &'a str,
            app_version: &'a str,
            open_session_id: Option<i64>,
            repo_ids: Vec<i64>,
        }
        let path = format!("/machines/{}", encode_uri_component(&self.machine_id));
        let response = self.put_host_json_once(
            &path,
            &Beat {
                name: &self.machine_name,
                platform: if cfg!(target_os = "macos") {
                    "macOS"
                } else if cfg!(target_os = "windows") {
                    "Windows"
                } else if cfg!(target_os = "linux") {
                    "Linux"
                } else {
                    std::env::consts::OS
                },
                app_version: env!("CARGO_PKG_VERSION"),
                open_session_id: None,
                repo_ids: Vec::new(),
            },
        )?;
        if !(200..300).contains(&response.status) {
            return Err(format!(
                "machine registration PUT {path} returned HTTP {}: {}",
                response.status,
                response.body_preview()
            ));
        }
        Ok(())
    }
}

fn read_raw(mut response: ureq::http::Response<Body>) -> Result<RawResponse, String> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let protocol_version = response
        .headers()
        .get(PROTOCOL_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_vec()
        .map_err(|err| format!("read response body (HTTP {status}): {err}"))?;
    Ok(RawResponse {
        status,
        content_type,
        protocol_version,
        body,
    })
}

/// Percent-encodes a single URL path segment (RFC 3986 unreserved characters stay literal).
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Generates a random 32-char lowercase hex identifier (16 random bytes).
pub fn random_hex_id(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|err| format!("generate random id: {err}"))?;
    Ok(hex::encode(buf))
}
