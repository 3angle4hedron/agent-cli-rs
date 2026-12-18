//! Refreshing the Claude Code OAuth access token.
//!
//! Credentials live in `~/.claude/.credentials.json` under `claudeAiOauth`
//! (`accessToken`, `refreshToken`, `expiresAt` in milliseconds since epoch).
//! When the access token has expired (or expires within [`REFRESH_SKEW_MS`])
//! and a refresh token is present, this module POSTs a standard OAuth 2.0
//! refresh-token grant to the token endpoint and writes the new tokens back
//! atomically with mode 0600, preserving the other fields of the file.
//!
//! The token endpoint and client id are public Claude Code OAuth constants
//! kept for compatibility with existing logins. `CLAUDE_CODE_RS_OAUTH_URL`
//! overrides the token URL (used by tests and by private gateways).

use crate::api::{AuthStyle, Credential};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Public OAuth client id used by Claude Code; the token endpoint ties
/// refresh tokens to it, so an existing login only refreshes with this id.
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// Default token endpoint.
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// Refresh when the token expires within this many milliseconds.
pub const REFRESH_SKEW_MS: u64 = 60_000;
/// Refresh grant type.
pub const GRANT_TYPE: &str = "refresh_token";

/// A successful token refresh.
#[derive(Debug, Clone)]
pub struct Refreshed {
    /// New access token.
    pub access_token: String,
    /// New refresh token, when the server rotated it.
    pub refresh_token: Option<String>,
    /// New expiry, milliseconds since epoch.
    pub expires_at_ms: u64,
}

/// Resolve the token endpoint: `CLAUDE_CODE_RS_OAUTH_URL` or the default.
pub fn token_url(env: &dyn Fn(&str) -> Option<String>) -> String {
    env("CLAUDE_CODE_RS_OAUTH_URL")
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| TOKEN_URL.to_string())
}

/// Resolve the client id: `CLAUDE_CODE_OAUTH_CLIENT_ID` or the public default.
pub fn client_id(env: &dyn Fn(&str) -> Option<String>) -> String {
    env("CLAUDE_CODE_OAUTH_CLIENT_ID")
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| CLIENT_ID.to_string())
}

fn error_text(text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let error = value.get("error").and_then(|e| e.as_str()).or_else(|| {
            value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
        });
        let description = value
            .get("error_description")
            .and_then(|d| d.as_str())
            .or_else(|| value.get("message").and_then(|m| m.as_str()));
        match (error, description) {
            (Some(kind), Some(desc)) => return format!("{kind}: {desc}"),
            (Some(kind), None) => return kind.to_string(),
            (None, Some(desc)) => return desc.to_string(),
            _ => {}
        }
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty error body".to_string()
    } else {
        trimmed.chars().take(200).collect()
    }
}

/// POST a refresh-token grant and return the new tokens.
pub fn refresh_access_token(url: &str, client_id: &str, refresh_token: &str, now_ms: u64) -> Result<Refreshed, String> {
    let http = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .user_agent(format!("claude-code-rs/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("cannot build HTTP client: {err}"))?;
    let body = json!({
        "grant_type": GRANT_TYPE,
        "refresh_token": refresh_token,
        "client_id": client_id,
    });
    let response = http
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .map_err(|err| format!("cannot reach the token endpoint {url}: {err}"))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|err| format!("cannot read the token response: {err}"))?;
    if !status.is_success() {
        return Err(format!(
            "token endpoint returned HTTP {}: {}",
            status.as_u16(),
            error_text(&text)
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|err| format!("cannot decode the token response: {err}"))?;
    let access_token = value
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "token response has no access_token".to_string())?;
    let refresh_token = value
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let expires_at_ms = if let Some(expires_at) = value.get("expires_at").and_then(|v| v.as_u64()) {
        // Accept seconds or milliseconds.
        if expires_at > 100_000_000_000 {
            expires_at
        } else {
            expires_at.saturating_mul(1000)
        }
    } else if let Some(expires_in) = value.get("expires_in").and_then(|v| v.as_u64()) {
        now_ms.saturating_add(expires_in.saturating_mul(1000))
    } else {
        now_ms.saturating_add(3_600_000)
    };
    Ok(Refreshed {
        access_token,
        refresh_token,
        expires_at_ms,
    })
}

/// Read `claudeAiOauth.refreshToken` (or a top-level `refreshToken`) from a
/// credentials file.
pub fn read_refresh_token(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("claudeAiOauth")
        .and_then(|o| o.get("refreshToken"))
        .or_else(|| value.get("refreshToken"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// True when the file has a refresh token for the OAuth login.
pub fn has_refresh_token(path: &Path) -> bool {
    read_refresh_token(path).is_some()
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".credentials.json");
    path.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

/// Write the refreshed tokens back to the credentials file atomically,
/// keeping every other field. The temporary file is created with mode 0600
/// (on Unix) before it is renamed over the original.
pub fn write_refreshed(path: &Path, refreshed: &Refreshed) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let mut document: Value =
        serde_json::from_str(&existing).map_err(|err| format!("invalid JSON in {}: {err}", path.display()))?;
    let Some(root) = document.as_object_mut() else {
        return Err(format!("{} does not hold a JSON object", path.display()));
    };
    let oauth = root.entry("claudeAiOauth".to_string()).or_insert_with(|| json!({}));
    let Some(oauth_map) = oauth.as_object_mut() else {
        return Err(format!("{}.claudeAiOauth is not a JSON object", path.display()));
    };
    oauth_map.insert("accessToken".to_string(), json!(refreshed.access_token));
    if let Some(token) = &refreshed.refresh_token {
        oauth_map.insert("refreshToken".to_string(), json!(token));
    }
    oauth_map.insert("expiresAt".to_string(), json!(refreshed.expires_at_ms));

    let mut encoded =
        serde_json::to_string_pretty(&document).map_err(|err| format!("cannot encode credentials: {err}"))?;
    encoded.push('\n');
    let temp = temp_path(path);
    let _ = std::fs::remove_file(&temp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|err| format!("cannot create {}: {err}", temp.display()))?;
    file.write_all(encoded.as_bytes())
        .map_err(|err| format!("cannot write {}: {err}", temp.display()))?;
    file.sync_all().ok();
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("cannot set permissions on {}: {err}", temp.display()))?;
    }
    std::fs::rename(&temp, path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("cannot replace {}: {err}", path.display())
    })
}

fn is_expired_soon(cred: &Credential, now_ms: u64) -> bool {
    match cred.expires_at_ms {
        Some(expiry) => expiry <= now_ms.saturating_add(REFRESH_SKEW_MS),
        None => false,
    }
}

/// Ensure a file-backed OAuth credential is fresh. Returns `Ok(None)` when no
/// refresh was needed, `Ok(Some(credential))` after a successful refresh, and
/// a plain explanation when the token is expired and cannot be refreshed.
pub fn ensure_fresh_credential(
    path: &Path,
    cred: &Credential,
    now_ms: u64,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Credential>, String> {
    if cred.style != AuthStyle::OAuth || !is_expired_soon(cred, now_ms) {
        return Ok(None);
    }
    let Some(refresh) = read_refresh_token(path) else {
        return Err(format!(
            "OAuth access token in {} is expired and it has no refreshToken; run `claude` to sign in again, or set ANTHROPIC_API_KEY",
            path.display()
        ));
    };
    let url = token_url(env);
    let id = client_id(env);
    let refreshed = refresh_access_token(&url, &id, &refresh, now_ms).map_err(|err| {
        format!("OAuth token refresh failed ({err}); run `claude` to sign in again, or set ANTHROPIC_API_KEY")
    })?;
    write_refreshed(path, &refreshed)
        .map_err(|err| format!("refreshed the OAuth token but could not save it: {err}"))?;
    Ok(Some(Credential {
        value: refreshed.access_token,
        style: AuthStyle::OAuth,
        source: format!("refreshed oauth token in {}", path.display()),
        expires_at_ms: Some(refreshed.expires_at_ms),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-oauth-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct TokenServer {
        url: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
    }

    fn start_token_server(status: u16, body: Value) -> TokenServer {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                while header_end.is_none() {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
                }
                let header_end = header_end.unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or("").to_string();
                let path = request_line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut length = 0usize;
                for line in lines {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body_bytes = buf[header_end + 4..].to_vec();
                while body_bytes.len() < length {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body_bytes.extend_from_slice(&chunk[..n]);
                }
                let parsed: Value =
                    serde_json::from_slice(&body_bytes[..length.min(body_bytes.len())]).unwrap_or(Value::Null);
                seen_thread.lock().unwrap().push((path, parsed));
                let payload = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    if status == 200 { "OK" } else { "Bad Request" },
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        TokenServer {
            url: format!("http://127.0.0.1:{port}/v1/oauth/token"),
            seen,
        }
    }

    fn credentials(expires_at: u64) -> String {
        format!(
            "{{\"claudeAiOauth\":{{\"accessToken\":\"old-access\",\"refreshToken\":\"r-token\",\"expiresAt\":{expires_at},\"scopes\":[\"user:inference\"],\"subscriptionType\":\"max\"}},\"other\":42}}"
        )
    }

    #[test]
    fn token_url_and_client_id_overrides() {
        let env = |name: &str| match name {
            "CLAUDE_CODE_RS_OAUTH_URL" => Some("http://127.0.0.1:9/token".to_string()),
            "CLAUDE_CODE_OAUTH_CLIENT_ID" => Some("custom-id".to_string()),
            _ => None,
        };
        assert_eq!(token_url(&env), "http://127.0.0.1:9/token");
        assert_eq!(client_id(&env), "custom-id");
        assert_eq!(token_url(&|_| None), TOKEN_URL);
        assert_eq!(client_id(&|_| None), CLIENT_ID);
    }

    #[test]
    fn refresh_posts_grant_and_updates_file() {
        let dir = tmp("refresh");
        let path = dir.join(".credentials.json");
        let now = 1_800_000_000_000u64;
        std::fs::write(&path, credentials(now - 5_000)).unwrap();
        let server = start_token_server(
            200,
            json!({"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600,"token_type":"Bearer"}),
        );
        let env = |name: &str| match name {
            "CLAUDE_CODE_RS_OAUTH_URL" => Some(server.url.clone()),
            _ => None,
        };
        let cred = Credential {
            value: "old-access".to_string(),
            style: AuthStyle::OAuth,
            source: format!("oauth token from {}", path.display()),
            expires_at_ms: Some(now - 5_000),
        };
        let fresh = ensure_fresh_credential(&path, &cred, now, &env)
            .unwrap()
            .expect("refreshed");
        assert_eq!(fresh.value, "new-access");
        assert_eq!(fresh.style, AuthStyle::OAuth);
        assert_eq!(fresh.expires_at_ms, Some(now + 3_600_000));
        assert!(fresh.source.contains("refreshed"));

        let seen = server.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/v1/oauth/token");
        assert_eq!(seen[0].1["grant_type"], "refresh_token");
        assert_eq!(seen[0].1["refresh_token"], "r-token");
        assert_eq!(seen[0].1["client_id"], CLIENT_ID);

        let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(written["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(written["claudeAiOauth"]["expiresAt"], json!(now + 3_600_000));
        assert_eq!(written["claudeAiOauth"]["subscriptionType"], "max");
        assert_eq!(written["other"], 42);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "credentials must stay mode 0600");
        }
        assert!(read_refresh_token(&path).as_deref() == Some("new-refresh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_token_needs_no_refresh() {
        let dir = tmp("fresh");
        let path = dir.join(".credentials.json");
        let now = 1_800_000_000_000u64;
        std::fs::write(&path, credentials(now + 3_600_000)).unwrap();
        let cred = Credential {
            value: "ok".to_string(),
            style: AuthStyle::OAuth,
            source: "file".to_string(),
            expires_at_ms: Some(now + 3_600_000),
        };
        let result = ensure_fresh_credential(&path, &cred, now, &|_| None).unwrap();
        assert!(result.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_refresh_explains_what_to_do() {
        let dir = tmp("fail");
        let path = dir.join(".credentials.json");
        let now = 1_800_000_000_000u64;
        std::fs::write(&path, credentials(now - 1)).unwrap();
        let server = start_token_server(
            400,
            json!({"error":"invalid_grant","error_description":"refresh token expired"}),
        );
        let env = |name: &str| match name {
            "CLAUDE_CODE_RS_OAUTH_URL" => Some(server.url.clone()),
            _ => None,
        };
        let cred = Credential {
            value: "old".to_string(),
            style: AuthStyle::OAuth,
            source: "file".to_string(),
            expires_at_ms: Some(now - 1),
        };
        let err = ensure_fresh_credential(&path, &cred, now, &env).unwrap_err();
        assert!(err.contains("OAuth token refresh failed"), "{err}");
        assert!(err.contains("invalid_grant"), "{err}");
        assert!(err.contains("run `claude` to sign in again"), "{err}");
        // The old file is untouched after a failed refresh.
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["claudeAiOauth"]["accessToken"], "old-access");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_refresh_token_is_clear_and_bearer_is_never_refreshed() {
        let dir = tmp("norefresh");
        let path = dir.join(".credentials.json");
        std::fs::write(&path, r#"{"claudeAiOauth":{"accessToken":"only","expiresAt":1}}"#).unwrap();
        let cred = Credential {
            value: "only".to_string(),
            style: AuthStyle::OAuth,
            source: "file".to_string(),
            expires_at_ms: Some(1),
        };
        let err = ensure_fresh_credential(&path, &cred, 1_000_000, &|_| None).unwrap_err();
        assert!(err.contains("no refreshToken"), "{err}");
        assert!(err.contains("run `claude`"), "{err}");

        let bearer = Credential {
            value: "tok".to_string(),
            style: AuthStyle::Bearer,
            source: "env".to_string(),
            expires_at_ms: Some(1),
        };
        assert!(ensure_fresh_credential(&path, &bearer, 1_000_000, &|_| None)
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
