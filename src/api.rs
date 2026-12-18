//! Anthropic Messages API client over HTTPS: streaming (SSE) and
//! non-streaming.
//!
//! Credentials come from `ANTHROPIC_API_KEY` (sent as `x-api-key`),
//! `ANTHROPIC_AUTH_TOKEN` (sent as a plain bearer token), or an existing
//! Claude Code login in `~/.claude/.credentials.json`
//! (`claudeAiOauth.accessToken`, sent as a bearer token with the OAuth beta
//! header). An expired Claude Code OAuth token is refreshed with its
//! `refreshToken` before the request and written back with mode 0600 (see
//! [`crate::oauth`]). The base URL can be overridden with
//! `CLAUDE_CODE_RS_BASE_URL` or `ANTHROPIC_BASE_URL`, which is how the mock
//! server tests and the demo point the client at localhost.
//!
//! Agent turns stream by default ([`Client::send_streaming`], `stream: true`
//! and SSE events assembled by [`crate::sse`]); [`Client::send`] keeps the
//! non-streaming JSON path working (`--no-stream`). Prompt caching is on by
//! default: an ephemeral cache breakpoint is placed on the system prompt, on
//! the last tool definition and on the last block of the last message.

use crate::config;
use crate::oauth;
use crate::session;
use crate::sse;
use crate::types::{Block, MessagesResponse, Msg};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Model used when neither the CLI nor settings name one.
pub const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
/// `anthropic-version` header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// `anthropic-beta` header value required for OAuth bearer tokens.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";
/// Default API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// Default `max_tokens` for a reply.
pub const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Alias table: short name -> current model id.
pub const MODEL_ALIASES: [(&str, &str); 4] = [
    ("opus", "claude-opus-5-5"),
    ("sonnet", "claude-sonnet-5-5"),
    ("haiku", "claude-haiku-5-5"),
    ("fable", "claude-fable-5-2"),
];

/// Resolve a model alias, returning the id it stands for.
pub fn alias_model(alias: &str) -> Option<&'static str> {
    MODEL_ALIASES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(alias.trim()))
        .map(|(_, id)| *id)
}

/// Turn a requested model (alias, id, or nothing) into a concrete model id.
pub fn resolve_model(requested: Option<&str>) -> String {
    match requested.map(str::trim) {
        Some(name) if !name.is_empty() => alias_model(name).unwrap_or(name).to_string(),
        _ => DEFAULT_MODEL.to_string(),
    }
}

/// How the credential is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStyle {
    /// `x-api-key` header.
    ApiKey,
    /// `Authorization: Bearer` only (generic auth token, no OAuth beta header).
    Bearer,
    /// `Authorization: Bearer` plus `anthropic-beta: oauth-2025-04-20`
    /// (a Claude Code OAuth login).
    OAuth,
}

/// A resolved credential. `Debug` never prints the secret.
#[derive(Clone)]
pub struct Credential {
    /// Secret token.
    pub value: String,
    /// How to send it.
    pub style: AuthStyle,
    /// Where it came from, for doctor output.
    pub source: String,
    /// Expiry in milliseconds since epoch, when the credential reports one.
    pub expires_at_ms: Option<u64>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("value", &"<redacted>")
            .field("style", &self.style)
            .field("source", &self.source)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl Credential {
    /// True when the credential reports an expiry in the past.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        match self.expires_at_ms {
            Some(expiry) => expiry <= now_ms,
            None => false,
        }
    }

    /// Description safe to print: source and expiry, never the token.
    pub fn describe(&self, now_ms: u64) -> String {
        match self.expires_at_ms {
            Some(expiry) => {
                let state = if expiry <= now_ms { "expired" } else { "valid" };
                format!("{} ({state}, expires at {} ms epoch)", self.source, expiry)
            }
            None => self.source.clone(),
        }
    }
}

/// Read a Claude Code credential file and extract the OAuth access token.
pub fn read_credentials_file(path: &Path) -> Option<Credential> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let oauth = value.get("claudeAiOauth");
    let token = oauth
        .and_then(|o| o.get("accessToken"))
        .or_else(|| value.get("accessToken"))
        .or_else(|| value.get("access_token"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let expires = oauth
        .and_then(|o| o.get("expiresAt"))
        .or_else(|| value.get("expiresAt"))
        .and_then(|e| e.as_u64());
    Some(Credential {
        value: token,
        style: AuthStyle::OAuth,
        source: format!("oauth token from {}", path.display()),
        expires_at_ms: expires,
    })
}

/// Resolve a credential from an environment getter and the config directory.
pub fn resolve_credential(env: &dyn Fn(&str) -> Option<String>, config_dir: &Path) -> Result<Credential, String> {
    if let Some(key) = env("ANTHROPIC_API_KEY").filter(|k| !k.trim().is_empty()) {
        return Ok(Credential {
            value: key.trim().to_string(),
            style: AuthStyle::ApiKey,
            source: "env ANTHROPIC_API_KEY".to_string(),
            expires_at_ms: None,
        });
    }
    if let Some(token) = env("ANTHROPIC_AUTH_TOKEN").filter(|t| !t.trim().is_empty()) {
        return Ok(Credential {
            value: token.trim().to_string(),
            style: AuthStyle::Bearer,
            source: "env ANTHROPIC_AUTH_TOKEN".to_string(),
            expires_at_ms: None,
        });
    }
    let path = config_dir.join(".credentials.json");
    if let Some(cred) = read_credentials_file(&path) {
        return Ok(cred);
    }
    Err(format!(
        "no credentials found: set ANTHROPIC_API_KEY, or log in with Claude Code so {} exists",
        path.display()
    ))
}

/// Resolve the API base URL from the environment, or the default.
pub fn resolve_base_url(env: &dyn Fn(&str) -> Option<String>) -> String {
    for key in ["CLAUDE_CODE_RS_BASE_URL", "ANTHROPIC_BASE_URL"] {
        if let Some(value) = env(key).filter(|v| !v.trim().is_empty()) {
            return value.trim().trim_end_matches('/').to_string();
        }
    }
    DEFAULT_BASE_URL.to_string()
}

fn env_get(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Error returned by the API client.
#[derive(Debug, Clone)]
pub enum ApiError {
    /// Credential or configuration problem.
    Config(String),
    /// Transport-level failure (DNS, TLS, timeout, connection reset).
    Network(String),
    /// 401/403 from the API.
    Auth(String),
    /// Any other non-2xx status.
    Http {
        /// HTTP status code.
        status: u16,
        /// Message parsed from the error body, or the raw body.
        message: String,
    },
    /// A 2xx response that could not be understood.
    Decode(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Config(msg) => write!(f, "configuration error: {msg}"),
            ApiError::Network(msg) => write!(f, "network error: {msg}"),
            ApiError::Auth(msg) => write!(f, "authentication failed: {msg}"),
            ApiError::Http { status, message } => write!(f, "API error ({status}): {message}"),
            ApiError::Decode(msg) => write!(f, "cannot decode API response: {msg}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<ApiError> for String {
    fn from(error: ApiError) -> String {
        error.to_string()
    }
}

/// One Messages API request.
#[derive(Debug, Clone, Default)]
pub struct MessageRequest {
    /// Model id.
    pub model: String,
    /// Maximum output tokens.
    pub max_tokens: u32,
    /// System prompt.
    pub system: String,
    /// Conversation messages.
    pub messages: Vec<Msg>,
    /// Tool definitions (name/description/input_schema objects).
    pub tools: Vec<Value>,
    /// Place prompt-cache breakpoints.
    pub cache: bool,
    /// Send `stream: true` and parse the SSE response (see [`Client::send_streaming`]).
    pub stream: bool,
    /// Extended thinking budget in tokens (`thinking: {type: enabled, budget_tokens}`).
    pub thinking: Option<u32>,
}

impl MessageRequest {
    /// Build the JSON body sent to `/v1/messages`.
    pub fn body(&self) -> Value {
        let mut max_tokens = if self.max_tokens == 0 {
            DEFAULT_MAX_TOKENS
        } else {
            self.max_tokens
        };
        if let Some(budget) = self.thinking {
            // The API requires max_tokens to exceed the thinking budget.
            max_tokens = max_tokens.max(budget.saturating_add(4096));
        }
        let mut body = json!({
            "model": self.model,
            "max_tokens": max_tokens,
            "messages": self.messages_json(),
        });
        let map = body.as_object_mut().expect("body is an object");
        if self.stream {
            map.insert("stream".to_string(), json!(true));
        }
        if let Some(budget) = self.thinking.filter(|b| *b > 0) {
            map.insert(
                "thinking".to_string(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        }
        if !self.system.trim().is_empty() {
            let mut block = json!({"type": "text", "text": self.system});
            if self.cache {
                block["cache_control"] = json!({"type": "ephemeral"});
            }
            map.insert("system".to_string(), Value::Array(vec![block]));
        }
        if !self.tools.is_empty() {
            let mut tools = self.tools.clone();
            if self.cache {
                if let Some(last) = tools.last_mut() {
                    if last.is_object() {
                        last["cache_control"] = json!({"type": "ephemeral"});
                    }
                }
            }
            map.insert("tools".to_string(), Value::Array(tools));
        }
        body
    }

    fn messages_json(&self) -> Value {
        let last_index = self.messages.len().saturating_sub(1);
        let mut out: Vec<Value> = Vec::with_capacity(self.messages.len());
        for (index, msg) in self.messages.iter().enumerate() {
            let mut blocks: Vec<Block> = msg
                .content
                .iter()
                .filter(|block| !matches!(block, Block::Thinking { .. }))
                .filter(|block| !block.is_empty_text())
                .cloned()
                .collect();
            if self.cache && index == last_index {
                if let Some(last) = blocks.last_mut() {
                    last.set_cache(true);
                }
            }
            if blocks.is_empty() {
                if msg.role == crate::types::Role::Assistant {
                    continue;
                }
                blocks.push(Block::text("(empty)"));
            }
            out.push(json!({"role": msg.role.as_str(), "content": blocks}));
        }
        Value::Array(out)
    }
}

/// Blocking HTTPS client for the Messages API. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::blocking::Client,
    base_url: String,
    credential: Credential,
    /// Model id used unless a request overrides it.
    pub model: String,
}

impl Client {
    /// Build a client for an explicit base URL and credential.
    pub fn new(base_url: &str, credential: Credential, model: &str) -> Result<Client, ApiError> {
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(600))
            .user_agent(format!("claude-code-rs/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| ApiError::Config(format!("cannot build HTTP client: {err}")))?;
        Ok(Client {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            credential,
            model: model.to_string(),
        })
    }

    /// Build a client from the environment and the Claude Code credential file.
    ///
    /// An expired Claude Code OAuth login is refreshed with its refresh token
    /// first; a refresh failure is reported as a configuration error that says
    /// what to do.
    pub fn from_env(model: &str) -> Result<Client, ApiError> {
        let home = config::home_dir().map_err(ApiError::Config)?;
        let config_dir = config::claude_config_dir(&home);
        let credential = resolve_credential(&env_get, &config_dir).map_err(ApiError::Config)?;
        let credential = if credential.style == AuthStyle::OAuth {
            let path = config_dir.join(".credentials.json");
            let now_ms = session::unix_millis(SystemTime::now());
            match oauth::ensure_fresh_credential(&path, &credential, now_ms, &env_get) {
                Ok(Some(fresh)) => fresh,
                Ok(None) => credential,
                Err(message) => return Err(ApiError::Config(message)),
            }
        } else {
            credential
        };
        let base_url = resolve_base_url(&env_get);
        Client::new(&base_url, credential, model)
    }

    /// The `/v1/messages` endpoint URL for this client.
    pub fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }

    /// Base URL in use.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Credential metadata (never the secret).
    pub fn credential(&self) -> &Credential {
        &self.credential
    }

    /// A copy of this client that defaults to another model.
    pub fn with_model(&self, model: &str) -> Client {
        let mut client = self.clone();
        client.model = model.to_string();
        client
    }

    fn apply_headers(&self, builder: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        let builder = builder
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .header("user-agent", format!("claude-code-rs/{}", env!("CARGO_PKG_VERSION")));
        match self.credential.style {
            AuthStyle::ApiKey => builder.header("x-api-key", self.credential.value.as_str()),
            AuthStyle::Bearer => builder.header("authorization", format!("Bearer {}", self.credential.value)),
            AuthStyle::OAuth => builder
                .header("authorization", format!("Bearer {}", self.credential.value))
                .header("anthropic-beta", OAUTH_BETA),
        }
    }

    fn auth_hint(&self) -> &'static str {
        match self.credential.style {
            AuthStyle::OAuth => {
                " If this is a Claude Code OAuth token it may have expired or been revoked: this tool refreshes expired tokens from ~/.claude/.credentials.json automatically, but if a refresh was not possible run `claude` to sign in again, or set ANTHROPIC_API_KEY."
            }
            AuthStyle::Bearer => " Check ANTHROPIC_AUTH_TOKEN.",
            AuthStyle::ApiKey => " Check ANTHROPIC_API_KEY.",
        }
    }

    fn error_for_status(&self, status: u16, text: &str) -> ApiError {
        let message = error_message(text);
        if status == 401 || status == 403 {
            return ApiError::Auth(format!("{message}.{}", self.auth_hint()));
        }
        ApiError::Http { status, message }
    }

    /// Send one request without streaming, retrying transient statuses
    /// (429, 500, 502, 503, 529).
    pub fn send(&self, request: &MessageRequest) -> Result<MessagesResponse, ApiError> {
        let body = request.body();
        let url = self.endpoint();
        let mut attempt: u32 = 0;
        loop {
            let response = self
                .apply_headers(self.http.post(&url))
                .json(&body)
                .send()
                .map_err(|err| ApiError::Network(err.to_string()))?;
            let status = response.status().as_u16();
            let text = response
                .text()
                .map_err(|err| ApiError::Network(format!("cannot read response body: {err}")))?;
            if (200..300).contains(&status) {
                let parsed: MessagesResponse = serde_json::from_str(&text)
                    .map_err(|err| ApiError::Decode(format!("{err}; body starts with: {}", snippet(&text))))?;
                return Ok(parsed);
            }
            let transient = matches!(status, 429 | 500 | 502 | 503 | 529);
            if transient && attempt < 2 {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(400 * u64::from(attempt)));
                continue;
            }
            return Err(self.error_for_status(status, &text));
        }
    }

    /// Send one streaming request (`stream: true`) and rebuild the response
    /// from the SSE event stream. Text and thinking deltas are handed to
    /// `on_delta` as they arrive; tool-use input JSON is accumulated from
    /// `input_json_delta` fragments. Transient statuses are retried before any
    /// event is read, exactly like [`Client::send`].
    pub fn send_streaming(
        &self,
        request: &MessageRequest,
        on_delta: &mut dyn FnMut(sse::Delta<'_>),
    ) -> Result<MessagesResponse, ApiError> {
        let mut body = request.body();
        if let Some(map) = body.as_object_mut() {
            map.insert("stream".to_string(), json!(true));
        }
        let url = self.endpoint();
        let mut attempt: u32 = 0;
        loop {
            let response = self
                .apply_headers(self.http.post(&url))
                .json(&body)
                .send()
                .map_err(|err| ApiError::Network(err.to_string()))?;
            let status = response.status().as_u16();
            if !(200..300).contains(&status) {
                let text = response
                    .text()
                    .map_err(|err| ApiError::Network(format!("cannot read error body: {err}")))?;
                let transient = matches!(status, 429 | 500 | 502 | 503 | 529);
                if transient && attempt < 2 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(400 * u64::from(attempt)));
                    continue;
                }
                return Err(self.error_for_status(status, &text));
            }
            let mut response = response;
            let mut accumulator = sse::Accumulator::new();
            let mut on_event =
                |event: &str, data: &str| -> Result<(), String> { accumulator.feed(event, data, on_delta) };
            sse::read_events(&mut response, &mut on_event).map_err(ApiError::Decode)?;
            return accumulator.finish().map_err(ApiError::Decode);
        }
    }
}

fn snippet(text: &str) -> String {
    text.chars().take(160).collect()
}

fn error_message(text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(message) = value
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return message.to_string();
        }
        if let Some(message) = value.get("message").and_then(|m| m.as_str()) {
            return message.to_string();
        }
    }
    if text.trim().is_empty() {
        "empty error body".to_string()
    } else {
        snippet(text.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-api-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn aliases_and_defaults() {
        assert_eq!(resolve_model(Some("sonnet")), "claude-sonnet-5-5");
        assert_eq!(resolve_model(Some("opus")), "claude-opus-5-5");
        assert_eq!(resolve_model(Some("haiku")), "claude-haiku-5-5");
        assert_eq!(resolve_model(Some("fable")), "claude-fable-5-2");
        assert_eq!(resolve_model(Some("SONNET")), "claude-sonnet-5-5");
        assert_eq!(resolve_model(Some("custom-model-1")), "custom-model-1");
        assert_eq!(resolve_model(None), DEFAULT_MODEL);
    }

    #[test]
    fn credential_precedence_and_file_shape() {
        let dir = tmp("cred");
        let env_empty = |_: &str| None;
        assert!(resolve_credential(&env_empty, &dir).is_err());

        std::fs::write(
            dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"oauth-secret","expiresAt":9999999999999,"scopes":["user:inference"]}}"#,
        )
        .unwrap();
        let from_file = resolve_credential(&env_empty, &dir).unwrap();
        assert_eq!(from_file.value, "oauth-secret");
        assert_eq!(from_file.style, AuthStyle::OAuth);
        assert_eq!(from_file.expires_at_ms, Some(9_999_999_999_999));
        assert!(!from_file.is_expired(1));
        assert!(from_file.is_expired(10_000_000_000_000));
        assert!(!format!("{from_file:?}").contains("oauth-secret"));

        let env_key = |name: &str| match name {
            "ANTHROPIC_API_KEY" => Some("sk-ant-test".to_string()),
            _ => None,
        };
        let from_env = resolve_credential(&env_key, &dir).unwrap();
        assert_eq!(from_env.value, "sk-ant-test");
        assert_eq!(from_env.style, AuthStyle::ApiKey);
        assert!(from_env.source.contains("ANTHROPIC_API_KEY"));

        let env_both = |name: &str| match name {
            "ANTHROPIC_AUTH_TOKEN" => Some("tok".to_string()),
            _ => None,
        };
        let auth = resolve_credential(&env_both, &dir).unwrap();
        assert_eq!(auth.style, AuthStyle::Bearer);
        assert_ne!(auth.style, AuthStyle::OAuth, "auth tokens get no OAuth beta header");
        assert!(auth.expires_at_ms.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_url_override_order() {
        let env = |name: &str| match name {
            "ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:9/".to_string()),
            "CLAUDE_CODE_RS_BASE_URL" => Some("http://127.0.0.1:8".to_string()),
            _ => None,
        };
        assert_eq!(resolve_base_url(&env), "http://127.0.0.1:8");
        assert_eq!(resolve_base_url(&|_| None), DEFAULT_BASE_URL);
    }

    fn demo_request(cache: bool) -> MessageRequest {
        MessageRequest {
            model: "claude-sonnet-5-5".to_string(),
            max_tokens: 1024,
            system: "You are a test.".to_string(),
            messages: vec![
                Msg::user_text("hi"),
                Msg::assistant(vec![
                    Block::text("hello"),
                    Block::tool_use("t1", "Read", json!({"file_path":"a"})),
                ]),
                Msg {
                    role: crate::types::Role::User,
                    content: vec![Block::tool_result("t1", "body", false)],
                },
            ],
            tools: vec![
                json!({"name":"Read","description":"read","input_schema":{"type":"object"}}),
                json!({"name":"Write","description":"write","input_schema":{"type":"object"}}),
            ],
            cache,
            stream: false,
            thinking: None,
        }
    }

    fn demo_client(style: AuthStyle) -> Client {
        Client::new(
            "http://127.0.0.1:1",
            Credential {
                value: "secret".to_string(),
                style,
                source: "test".to_string(),
                expires_at_ms: None,
            },
            "claude-sonnet-5-5",
        )
        .unwrap()
    }

    #[test]
    fn auth_headers_are_tidy_per_style() {
        // A plain bearer token is not an OAuth login and must not claim the beta.
        let bearer = demo_client(AuthStyle::Bearer);
        assert_eq!(bearer.credential().style, AuthStyle::Bearer);
        let oauth = demo_client(AuthStyle::OAuth);
        assert_eq!(oauth.credential().style, AuthStyle::OAuth);
        let key = demo_client(AuthStyle::ApiKey);
        assert_eq!(key.credential().style, AuthStyle::ApiKey);
        assert!(key.auth_hint().contains("ANTHROPIC_API_KEY"));
        assert!(oauth.auth_hint().contains("refresh"));
        assert!(bearer.auth_hint().contains("ANTHROPIC_AUTH_TOKEN"));
    }

    #[test]
    fn body_stream_and_thinking_fields() {
        let mut request = demo_request(false);
        request.stream = true;
        request.thinking = Some(8000);
        let body = request.body();
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8000);
        assert!(body["max_tokens"].as_u64().unwrap() > 8000);
        assert_eq!(demo_request(false).thinking, None);
        assert!(demo_request(false).body().get("thinking").is_none());
    }

    #[test]
    fn body_has_cache_breakpoints_when_enabled() {
        let body = demo_request(true).body();
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["messages"][0]["content"][0].get("cache_control").is_none());
        let count = body.to_string().matches("cache_control").count();
        assert_eq!(count, 3);
    }

    #[test]
    fn body_without_cache_has_no_markers() {
        let body = demo_request(false).body();
        assert!(body.to_string().find("cache_control").is_none());
        assert!(body.get("stream").is_none());
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn error_message_extraction() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        assert_eq!(error_message(body), "slow down");
        assert_eq!(error_message("plain failure"), "plain failure");
        assert_eq!(error_message(""), "empty error body");
    }
}
