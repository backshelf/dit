//! Optional OpenAI-compatible LLM client for turning a set's [`DetailedDiff`] into a concise commit message.
//!
//! One wire format (`/chat/completions`) covers OpenRouter, Gemini's OpenAI-compatible endpoint, local servers
//! (Ollama, LM Studio, llama.cpp), and any custom OpenAI-compatible provider. API keys live in the [`TokenStore`]
//! under [`LLM_API_KEY_SECRET`], never in `config.toml`.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ureq::Agent;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::diff::DetailedDiff;
use crate::remote::{Token, TokenStore};

/// The Keychain account name under `dit`'s service for the user's LLM API key.
pub const LLM_API_KEY_SECRET: &str = "llm-api-key";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Presets for common OpenAI-compatible providers. Each variant owns its default endpoint URL, default model, and
/// whether an API key is required.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LlmProvider {
    #[default]
    Off,
    Openrouter,
    Gemini,
    Local,
    Custom,
}

impl LlmProvider {
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            LlmProvider::Openrouter => Some("https://openrouter.ai/api/v1"),
            LlmProvider::Gemini => Some("https://generativelanguage.googleapis.com/v1beta/openai"),
            LlmProvider::Local => Some("http://localhost:11434/v1"),
            LlmProvider::Off | LlmProvider::Custom => None,
        }
    }

    pub fn default_model(self) -> Option<&'static str> {
        match self {
            LlmProvider::Openrouter => Some("google/gemini-2.5-flash"),
            LlmProvider::Gemini => Some("gemini-2.5-flash"),
            LlmProvider::Off | LlmProvider::Local | LlmProvider::Custom => None,
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, LlmProvider::Openrouter | LlmProvider::Gemini)
    }
}

/// Non-secret LLM settings stored in `config.toml` under `[llm]`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub provider: LlmProvider,
    /// OpenAI-compatible base URL; overrides the provider's default when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Model identifier; overrides the provider's default when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl LlmConfig {
    pub fn is_enabled(&self) -> bool {
        self.provider != LlmProvider::Off
    }

    pub fn resolved_base_url(&self) -> Option<String> {
        let raw = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.provider.default_base_url())?;
        Some(raw.trim_end_matches('/').to_string())
    }

    pub fn resolved_model(&self) -> Option<String> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.provider.default_model())
            .map(str::to_owned)
    }

    /// Whether this config has everything it needs to send a request.
    pub fn is_ready(&self, has_api_key: bool) -> bool {
        self.is_enabled()
            && self.resolved_base_url().is_some()
            && self.resolved_model().is_some()
            && (!self.provider.requires_api_key() || has_api_key)
    }
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("AI commit messages are turned off. Configure a provider in Settings first.")]
    NotConfigured,
    #[error("Enter a valid http:// or https:// endpoint URL for your LLM provider.")]
    BadUrl,
    #[error("Enter a model name for your LLM provider.")]
    MissingModel,
    #[error("Add an API key for your LLM provider in Settings.")]
    MissingApiKey,
    #[error("Couldn't reach the LLM endpoint: {0}")]
    Network(String),
    #[error("The LLM provider refused the API key ({0}).")]
    Auth(String),
    #[error("The LLM provider rate-limited the request ({0}).")]
    RateLimit(String),
    #[error("The LLM provider returned an error: {0}")]
    Api(String),
    #[error("The LLM returned an empty commit message.")]
    EmptyResponse,
    #[error("The LLM ran out of tokens before finishing a commit message.")]
    Truncated,
}

/// Reads the stored LLM API key from `tokens`, if any.
pub fn load_api_key(tokens: &dyn TokenStore) -> Option<Token> {
    tokens.get_named(LLM_API_KEY_SECRET).ok().flatten()
}

/// Saves or clears the LLM API key in `tokens`.
pub fn save_api_key(tokens: &dyn TokenStore, key: Option<&str>) -> Result<(), String> {
    match key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) => tokens
            .set_named(LLM_API_KEY_SECRET, &Token::new(secret.to_string()))
            .map_err(|e| e.to_string()),
        None => tokens
            .delete_named(LLM_API_KEY_SECRET)
            .map_err(|e| e.to_string()),
    }
}

/// The eight canonical conventional commit types for `dit`, in tie-break priority order.
pub const CONVENTIONAL_TYPES: [&str; 8] = [
    "harmony",
    "rhythm",
    "write",
    "sound",
    "mix",
    "master",
    "structure",
    "chore",
];

const SYSTEM_PROMPT: &str = "\
You write single-line Conventional Commit messages for DAW music project diffs.

Format:
<type>(<scope>): <description>
or, when scope should be omitted:
<type>: <description>

Types (pick the SINGLE most dominant type; no catch-alls like wip/session/update):
1. harmony   - chords, progressions, voicings, pads, polyphonic harmonic edits, key/scale changes
2. rhythm    - drums, percussion, groove, rhythmic bass patterns, timing/swing
3. write     - melodies, vocals, songwriting, leads, general MIDI/audio parts or takes
4. sound     - sound design, synth/instrument patches, sample swaps
5. mix       - volume/pan/sends/mute, EQ, compression, reverb/delay, FX chains, mix automation
6. master    - master/main bus processing and loudness
7. structure - arrangement, song sections/locators, clip placement/length, tempo, time sig, scenes, track adds/removes
8. chore     - housekeeping: track renames, grouping, freezing, routing, DAW version updates, cleanup

Tie-break: if a diff spans multiple types, pick the highest-priority dominant change (musical creation > sound > mix > master > structure > chore).

Scope rules:
- One lowercase slug only (letters, digits, hyphens — e.g. drums, synths, bass, vox, chords, chorus). Never comma-separate scopes.
- Derive scope from the track group name with DAW-generated track numbers stripped (e.g. drums, synths, chords).
- If ungrouped and a single track has a clear musical name (Lead Vox, Sub Bass, Kick), use a short slug from it (vox, bass, kick).
- For `structure`, you may use a song section locator name as scope (structure(chorus): ...).
- OMIT scope completely (`type: description`) when:
  * type is `master`
  * the only names are generic/default track names with no meaningful group
  * two or more unrelated groups changed (mention them in the description instead)
- Never write placeholder scopes like (none), (n/a), (general), (all), or (track).

Description rules:
- Output ONLY the single commit message line. No quotes, no markdown, no bullets, no prefix like \"Commit message:\".
- Lowercase, past tense (added, tightened, tweaked, rebalanced), no trailing period, under 72 characters.
- Only describe changes present in the diff. Never invent changes.
- When a diff only lists \"Plugin state blobs changed\", treat it as low-confidence: if 1-2 plugins on a clear track changed, summarize as a patch/sound tweak (e.g. sound(...): tweaked ...) without claiming specific parameter edits; never let blob-only plugin churn override concrete musical or mix edits.

Examples:
Diff:
Tracks changed:
- [midi] 14-Serum 2 (in group: SYNTHS > Main Chords): +Glue Compressor; tweaked EQ Eight (Band 1 Freq: 120 -> 180)
- [midi] 15-Pigments (in group: SYNTHS > Main Chords): +Glue Compressor
Message:
mix(chords): added glue compression and eq tweaks to main synths

Diff:
Tracks changed:
- [midi] 15-Serum 2 (in group: 8-GROUP): +Compressor
Message:
mix: added compressor to 15-serum 2

Diff:
Tracks changed:
- [midi] Pad (in group: 12-SYNTHS) [chain: Pigments]: edited MIDI notes in \"Chorus Chords\" (+8 notes, polyphonic chords, C3-G4, in Chorus)
Message:
harmony(synths): expanded chorus chord voicings on pigments

Diff:
tempo 120 -> 126
Tracks changed:
- [audio] Kick (in group: 61 DRUMS): volume -2.0 dB -> 0.0 dB
- [audio] Snare (in group: 61 DRUMS): volume -4.5 dB -> -2.5 dB; increased send to A Reverb
Message:
mix(drums): rebalanced kick and snare levels and bumped tempo to 126

Diff:
Tracks changed:
- [midi] Bass (in group: BASS) [chain: Serum 2]: tweaked Serum 2
Samples replaced: sub_808.wav
Message:
sound(bass): tweaked serum 2 patch and swapped sub sample

Diff:
Section MainTrack changed: +Limiter; tweaked Limiter (Ceiling: 0 -> -0.3)
Message:
master: added limiter and trimmed ceiling to -0.3 dB";

/// Builds the system prompt for `daw`, appending any DAW-specific guidance from [`crate::Daw::llm_prompt_hint`].
pub fn build_system_prompt(daw: Option<&dyn crate::Daw>) -> String {
    match daw.and_then(|d| d.llm_prompt_hint()) {
        Some(hint) => format!("{SYSTEM_PROMPT}\n\n{hint}"),
        None => SYSTEM_PROMPT.to_string(),
    }
}

/// Builds the user prompt sent alongside [`SYSTEM_PROMPT`].
pub fn build_user_prompt(
    diff: &DetailedDiff,
    set_name: Option<&str>,
    recent_commits: &[String],
) -> String {
    let body = diff.to_prompt_text(set_name);
    if recent_commits.is_empty() {
        return format!("Diff:\n{body}\n\nWrite the commit message:");
    }
    let history = recent_commits
        .iter()
        .map(|msg| format!("- {msg}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Recent commits (newest first):\n{history}\n\nDiff:\n{body}\n\nWrite the commit message:"
    )
}

/// Generates a single-line commit message for `diff` using `config` and an optional `api_key`.
pub fn generate_commit_message(
    config: &LlmConfig,
    api_key: Option<&Token>,
    diff: &DetailedDiff,
    set_name: Option<&str>,
    recent_commits: &[String],
) -> Result<String, LlmError> {
    generate_commit_message_inner(None, config, api_key, diff, set_name, recent_commits)
}

/// Like [`generate_commit_message`], incorporating DAW-owned prompt hints and track-prefix rules.
pub fn generate_commit_message_for_daw(
    daw: &dyn crate::Daw,
    config: &LlmConfig,
    api_key: Option<&Token>,
    diff: &DetailedDiff,
    set_name: Option<&str>,
    recent_commits: &[String],
) -> Result<String, LlmError> {
    generate_commit_message_inner(Some(daw), config, api_key, diff, set_name, recent_commits)
}

fn generate_commit_message_inner(
    daw: Option<&dyn crate::Daw>,
    config: &LlmConfig,
    api_key: Option<&Token>,
    diff: &DetailedDiff,
    set_name: Option<&str>,
    recent_commits: &[String],
) -> Result<String, LlmError> {
    let system = build_system_prompt(daw);
    let prompt = build_user_prompt(diff, set_name, recent_commits);
    let completion = complete(config, api_key, &system, &prompt)?;
    clean_response_with(&completion.content, daw).ok_or_else(|| completion.empty_error())
}

/// Sends a minimal prompt to verify the configured endpoint, model, and API key work.
pub fn test_connection(config: &LlmConfig, api_key: Option<&Token>) -> Result<(), LlmError> {
    let completion = complete(config, api_key, "Reply with the single word ok.", "Ping")?;
    if completion.content.trim().is_empty() {
        return Err(completion.empty_error());
    }
    Ok(())
}

fn chat_completions_url(base: &str) -> Result<String, LlmError> {
    let trimmed = base.trim().trim_end_matches('/');
    let uri: Uri = trimmed.parse().map_err(|_| LlmError::BadUrl)?;
    let scheme = uri.scheme_str().ok_or(LlmError::BadUrl)?;
    if !matches!(scheme, "http" | "https") || uri.authority().is_none() {
        return Err(LlmError::BadUrl);
    }
    if trimmed.ends_with("/chat/completions") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

fn build_agent() -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(crate::remote::tls_provider()))
        .build();
    Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .into()
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
struct ReasoningConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: [ChatMessage<'a>; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: Option<ChatChoiceMessage>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

struct Completion {
    content: String,
    finish_reason: Option<String>,
}

impl Completion {
    fn empty_error(&self) -> LlmError {
        if self.finish_reason.as_deref() == Some("length") {
            LlmError::Truncated
        } else {
            LlmError::EmptyResponse
        }
    }
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorDetail>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ErrorDetail {
    Object { message: Option<String> },
    Text(String),
}

fn extract_api_error(status: u16, body: &str) -> String {
    if let Ok(env) = serde_json::from_str::<ErrorEnvelope>(body) {
        if let Some(detail) = env.error {
            match detail {
                ErrorDetail::Object { message: Some(msg) } if !msg.trim().is_empty() => {
                    return msg.trim().to_string();
                }
                ErrorDetail::Text(msg) if !msg.trim().is_empty() => {
                    return msg.trim().to_string();
                }
                _ => {}
            }
        }
        if let Some(msg) = env.message
            && !msg.trim().is_empty()
        {
            return msg.trim().to_string();
        }
    }
    let snippet: String = body.trim().chars().take(160).collect();
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

fn is_openrouter(provider: LlmProvider, url: &str) -> bool {
    provider == LlmProvider::Openrouter || url.contains("openrouter.ai")
}

fn complete(
    config: &LlmConfig,
    api_key: Option<&Token>,
    system: &str,
    user: &str,
) -> Result<Completion, LlmError> {
    if !config.is_enabled() {
        return Err(LlmError::NotConfigured);
    }
    let base = config.resolved_base_url().ok_or(LlmError::BadUrl)?;
    let url = chat_completions_url(&base)?;
    let model = config.resolved_model().ok_or(LlmError::MissingModel)?;
    if config.provider.requires_api_key() && api_key.is_none() {
        return Err(LlmError::MissingApiKey);
    }

    let agent = build_agent();
    // Never pass a restrictive `max_tokens` cap: reasoning models (DeepSeek, GLM, Gemini 2.5, o-series)
    // spend `max_tokens` on internal thinking first and return empty `content` with `finish_reason: "length"`.
    // On OpenRouter, ask for low reasoning effort so thinking models stay fast without over-deliberating.
    let reasoning =
        is_openrouter(config.provider, &url).then_some(ReasoningConfig { effort: "low" });
    let full = ChatRequest {
        model: &model,
        messages: [
            ChatMessage {
                role: "system",
                content: system,
            },
            ChatMessage {
                role: "user",
                content: user,
            },
        ],
        temperature: Some(0.2),
        reasoning,
    };
    let (status, body) = send_chat(&agent, &url, config.provider, api_key, &full)?;
    // Some endpoints reject `temperature` or `reasoning` with HTTP 400; retry once with `{ model, messages }`.
    let (status, body) =
        if status == 400 && (body.contains("temperature") || body.contains("reasoning")) {
            let minimal = ChatRequest {
                model: &model,
                messages: full.messages,
                temperature: None,
                reasoning: None,
            };
            send_chat(&agent, &url, config.provider, api_key, &minimal)?
        } else {
            (status, body)
        };

    if status == 401 || status == 403 {
        return Err(LlmError::Auth(extract_api_error(status, &body)));
    }
    if status == 429 {
        return Err(LlmError::RateLimit(extract_api_error(status, &body)));
    }
    if !(200..300).contains(&status) {
        return Err(LlmError::Api(extract_api_error(status, &body)));
    }

    let parsed: ChatResponse = serde_json::from_str(&body)
        .map_err(|e| LlmError::Api(format!("unexpected response JSON: {e}")))?;
    let mut saw_length = false;
    for choice in parsed.choices {
        if choice.finish_reason.as_deref() == Some("length") {
            saw_length = true;
        }
        if let Some(content) = choice.message.and_then(|msg| msg.content)
            && !content.trim().is_empty()
        {
            return Ok(Completion {
                content,
                finish_reason: choice.finish_reason,
            });
        }
    }
    if saw_length {
        Err(LlmError::Truncated)
    } else {
        Err(LlmError::EmptyResponse)
    }
}

fn send_chat(
    agent: &Agent,
    url: &str,
    provider: LlmProvider,
    api_key: Option<&Token>,
    payload: &ChatRequest<'_>,
) -> Result<(u16, String), LlmError> {
    let mut req = agent
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");
    if let Some(key) = api_key {
        req = req.header("Authorization", &format!("Bearer {}", key.secret()));
    }
    if is_openrouter(provider, url) {
        req = req
            .header("HTTP-Referer", "https://github.com/backshelf/dit")
            .header("X-Title", "dit");
    }
    let mut response = req
        .send_json(payload)
        .map_err(|e| LlmError::Network(e.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .map_err(|e| LlmError::Network(e.to_string()))?;
    Ok((status, body))
}

/// Strips `<think>...</think>` reasoning blocks, code fences, chatty prefixes, quotes, and extra lines from a
/// model's reply so small or reasoning models still yield a single clean commit message line.
pub fn clean_response_with(raw: &str, daw: Option<&dyn crate::Daw>) -> Option<String> {
    let without_think = strip_think_blocks(raw);
    let mut text = without_think.trim();

    // Unwrap a single fenced code block if the model wrapped its answer in ```...```.
    if let Some(rest) = text.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map_or(rest, |(_, tail)| tail);
        text = after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .trim();
    }

    // Take the first meaningful line.
    let mut line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))?;

    // Strip common prefixes small models sometimes add despite instructions.
    loop {
        let lower = line.to_ascii_lowercase();
        let next = if lower.starts_with("commit message:") {
            &line["commit message:".len()..]
        } else if lower.starts_with("message:") {
            &line["message:".len()..]
        } else if lower.starts_with("summary:") {
            &line["summary:".len()..]
        } else if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            rest
        } else {
            break;
        };
        line = next.trim();
    }

    // Strip matching outer quotes or backticks.
    for (open, close) in [
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('\u{201c}', '\u{201d}'),
    ] {
        if let Some(inner) = line.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
            line = inner.trim();
        }
    }

    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let without_period = collapsed.trim_end_matches('.').trim();
    if without_period.is_empty() {
        return None;
    }
    Some(normalize_conventional(without_period, daw))
}

/// Cleans an LLM commit message reply without DAW-specific prefix rules.
#[cfg(test)]
fn clean_response(raw: &str) -> Option<String> {
    clean_response_with(raw, None)
}

const PLACEHOLDER_SCOPES: [&str; 15] = [
    "none", "n/a", "na", "null", "general", "all", "misc", "other", "unknown", "track", "tracks",
    "song", "set", "main", "group",
];

/// Normalizes a `type(scope): desc` or `type: desc` line when `type` is one of [`CONVENTIONAL_TYPES`]:
/// lowercases type & scope, strips DAW numbering prefixes or placeholder scopes (like `none`, `general`,
/// `8-group`, or `master(master)`), and lowercases a capitalized first word while preserving acronyms (`EQ`).
fn normalize_conventional(line: &str, daw: Option<&dyn crate::Daw>) -> String {
    let Some((prefix, raw_desc)) = line.split_once(':') else {
        return line.to_string();
    };
    let desc = normalize_description(raw_desc.trim());
    if desc.is_empty() {
        return line.to_string();
    }
    let prefix = prefix.trim();
    let (raw_type, raw_scope) = match prefix.split_once('(') {
        Some((t, rest)) => match rest.strip_suffix(')') {
            Some(scope) => (t.trim(), Some(scope.trim())),
            None => return line.to_string(),
        },
        None => (prefix, None),
    };
    let kind = raw_type.to_ascii_lowercase();
    if !CONVENTIONAL_TYPES.contains(&kind.as_str()) {
        return line.to_string();
    }
    let cleaned_scope = raw_scope.and_then(|s| clean_scope(&kind, s, daw));
    match cleaned_scope {
        Some(scope) => format!("{kind}({scope}): {desc}"),
        None => format!("{kind}: {desc}"),
    }
}

fn clean_scope(kind: &str, raw: &str, daw: Option<&dyn crate::Daw>) -> Option<String> {
    if kind == "master" || raw.contains(',') || raw.contains('/') {
        return None;
    }
    let lowered = raw.trim().to_ascii_lowercase();
    let stripped = match daw {
        Some(daw) => daw.strip_track_prefix(&lowered),
        None => strip_daw_prefix(&lowered),
    };
    let slug: String = stripped
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty()
        || PLACEHOLDER_SCOPES.contains(&slug.as_str())
        || slug == "audio"
        || slug == "midi"
    {
        return None;
    }
    Some(slug)
}

fn strip_daw_prefix(s: &str) -> &str {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let rest = s[digits..].trim_start_matches(['-', ' ', '_']);
        if !rest.is_empty() {
            return rest;
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_lowercase()
        && matches!(bytes[1], b'-' | b' ')
        && bytes[2].is_ascii_alphabetic()
    {
        return s[2..].trim_start();
    }
    s
}

/// Lowercases a single leading capitalized word (`Added` -> `added`) while leaving acronyms (`EQ`, `MIDI`) intact.
fn normalize_description(desc: &str) -> String {
    let mut chars = desc.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let second = chars.next();
    if first.is_ascii_uppercase() && second.is_some_and(|c| c.is_ascii_lowercase()) {
        let mut out = String::with_capacity(desc.len());
        out.push(first.to_ascii_lowercase());
        out.push_str(&desc[first.len_utf8()..]);
        out
    } else {
        desc.to_string()
    }
}

fn strip_think_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = &rest[start + "<think>".len()..];
        let lower_after = after_open.to_ascii_lowercase();
        match lower_after.find("</think>") {
            Some(end) => rest = &after_open[end + "</think>".len()..],
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::diff::TrackChange;
    use crate::meta::TrackKind;

    fn mock_server(status: &str, body: &str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let body = body.to_string();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                req_bytes.extend_from_slice(&chunk[..n]);
                if expected_total.is_none()
                    && let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let header_end = pos + 4;
                    let headers = String::from_utf8_lossy(&req_bytes[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    expected_total = Some(header_end + content_len);
                }
                if expected_total.is_some_and(|total| req_bytes.len() >= total) {
                    break;
                }
            }
            let received = String::from_utf8_lossy(&req_bytes).into_owned();
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            received
        });
        (format!("http://{addr}/v1"), handle)
    }

    #[test]
    fn clean_response_strips_thinking_fences_prefixes_quotes_and_normalizes_conventional_format() {
        assert_eq!(
            clean_response(
                "<think>hmm lots of synths</think>\nCommit message: \"Mix(61 DRUMS): Added glue compression.\"\nExtra line"
            ),
            Some("mix(drums): added glue compression".to_string())
        );
        assert_eq!(
            clean_response("```\n- MIX(none): Tweaked 1-serum.\n```"),
            Some("mix: tweaked 1-serum".to_string())
        );
        assert_eq!(
            clean_response("mix(8-GROUP): added compressor to 15-serum 2"),
            Some("mix: added compressor to 15-serum 2".to_string())
        );
        assert_eq!(
            clean_response("master(master): Added limiter."),
            Some("master: added limiter".to_string())
        );
        assert_eq!(
            clean_response("mix(drums, bass): Rebalanced levels."),
            Some("mix: rebalanced levels".to_string())
        );
        assert_eq!(
            clean_response("mix(vox): EQ cuts on harsh mids"),
            Some("mix(vox): EQ cuts on harsh mids".to_string())
        );
        assert_eq!(
            clean_response("tweaked drum bus levels."),
            Some("tweaked drum bus levels".to_string())
        );
        assert_eq!(clean_response("<think>only thinking</think>   "), None);
    }

    #[test]
    fn provider_presets_resolve_default_urls_models_and_key_requirements() {
        let or = LlmConfig {
            provider: LlmProvider::Openrouter,
            ..LlmConfig::default()
        };
        assert_eq!(
            or.resolved_base_url().as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            or.resolved_model().as_deref(),
            Some("google/gemini-2.5-flash")
        );
        assert!(!or.is_ready(false));
        assert!(or.is_ready(true));

        let local = LlmConfig {
            provider: LlmProvider::Local,
            base_url: None,
            model: Some("qwen2.5:7b".to_string()),
        };
        assert_eq!(
            local.resolved_base_url().as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert!(local.is_ready(false));
    }

    #[test]
    fn generate_commit_message_calls_openai_compatible_endpoint_and_cleans_reply() {
        let reply = r#"{"choices":[{"message":{"content":"<think>check</think>\n\"mix(chords): added compression to main chords synths\""}}]}"#;
        let (base_url, handle) = mock_server("200 OK", reply);
        let config = LlmConfig {
            provider: LlmProvider::Custom,
            base_url: Some(base_url),
            model: Some("deepseek-flash".to_string()),
        };
        let diff = DetailedDiff {
            tracks_changed: vec![TrackChange {
                name: "15-Serum 2".to_string(),
                renamed_from: None,
                kind: Some(TrackKind::Midi),
                group: Some("Main Chords".to_string()),
                existing_devices: vec!["Serum 2".to_string()],
                devices_added: vec!["Glue Compressor".to_string()],
                devices_removed: vec![],
                details: vec!["tweaked Serum 2".to_string()],
                blob_only_plugins: vec![],
            }],
            ..DetailedDiff::default()
        };
        let key = Token::new("sk-test-123".to_string());
        let recent = vec!["harmony(chords): sketched chorus progression".to_string()];
        let msg =
            generate_commit_message(&config, Some(&key), &diff, Some("my song"), &recent).unwrap();
        assert_eq!(msg, "mix(chords): added compression to main chords synths");

        let received = handle.join().unwrap();
        assert!(received.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(
            received
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-test-123")
        );
        assert!(received.contains("Glue Compressor"));
        assert!(received.contains("Main Chords"));
        assert!(received.contains("sketched chorus progression"));
    }

    #[test]
    fn unauthorized_response_surfaces_clear_auth_error() {
        let (base_url, handle) =
            mock_server("401 Unauthorized", r#"{"error":{"message":"invalid key"}}"#);
        let config = LlmConfig {
            provider: LlmProvider::Custom,
            base_url: Some(base_url),
            model: Some("test-model".to_string()),
        };
        let err = test_connection(&config, Some(&Token::new("bad".into()))).unwrap_err();
        let _ = handle.join();
        assert!(matches!(err, LlmError::Auth(ref msg) if msg == "invalid key"));
    }

    #[test]
    fn request_omits_max_tokens_so_reasoning_models_are_not_truncated() {
        let reply = r#"{"choices":[{"finish_reason":"stop","message":{"content":"mix(drums): tightened snare compression"}}]}"#;
        let (base_url, handle) = mock_server("200 OK", reply);
        let config = LlmConfig {
            provider: LlmProvider::Openrouter,
            base_url: Some(base_url),
            model: Some("deepseek/deepseek-chat".to_string()),
        };
        let diff = DetailedDiff {
            tracks_changed: vec![TrackChange {
                name: "Snare".to_string(),
                renamed_from: None,
                kind: Some(TrackKind::Audio),
                group: Some("DRUMS".to_string()),
                existing_devices: vec![],
                devices_added: vec!["Compressor".to_string()],
                devices_removed: vec![],
                details: vec![],
                blob_only_plugins: vec![],
            }],
            ..DetailedDiff::default()
        };
        let key = Token::new("sk-or-test".to_string());
        let msg = generate_commit_message(&config, Some(&key), &diff, None, &[]).unwrap();
        assert_eq!(msg, "mix(drums): tightened snare compression");

        let received = handle.join().unwrap();
        let (_, json_body) = received.split_once("\r\n\r\n").unwrap();
        let payload: serde_json::Value = serde_json::from_str(json_body).unwrap();
        assert!(
            payload.get("max_tokens").is_none(),
            "must not send a restrictive max_tokens cap that truncates reasoning models: {payload}"
        );
        assert_eq!(payload["reasoning"]["effort"], "low");
    }

    #[test]
    fn truncated_reasoning_response_reports_token_limit_error() {
        let reply = r#"{"choices":[{"finish_reason":"length","message":{"content":"","reasoning":"analyzing 52 tracks..."}}]}"#;
        let (base_url, handle) = mock_server("200 OK", reply);
        let config = LlmConfig {
            provider: LlmProvider::Custom,
            base_url: Some(base_url),
            model: Some("glm-5.3".to_string()),
        };
        let err = generate_commit_message(&config, None, &DetailedDiff::default(), None, &[])
            .unwrap_err();
        let _ = handle.join();
        assert!(
            matches!(err, LlmError::Truncated),
            "expected Truncated error when finish_reason is length, got: {err:?}"
        );
    }
}
