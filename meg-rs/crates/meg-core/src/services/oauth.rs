//! Remote MCP OAuth 2.1 + PKCE (S256) with loopback redirect and OS Credential Vault persistence.
//!
//! Enforces HTTPS-only remote authorization/token endpoints (loopback HTTP allowed for local/test),
//! strict CSRF `state` verification, no-redirect token exchange, and split access/refresh vault
//! entries (`mcp_at_*` / `mcp_rt_*`) to stay within Windows Credential Manager's 2048-byte blob cap.

use crate::providers::{vault, Secret};
use crate::services::security::sha256_hex;
use crate::CancellationToken;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpOAuthConfig {
    pub authorization_url: String,
    pub token_url: String,
    pub client_id: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub redirect_port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub method: &'static str,
}

#[derive(Debug, Clone)]
pub struct OAuthTokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OAuthContext {
    pub server_name: String,
    pub config: McpOAuthConfig,
    pub vault_scope: Option<String>,
}

/// Validate that an OAuth endpoint URL uses HTTPS for remote hosts (loopback HTTP allowed),
/// and contains no embedded username/password credentials.
pub fn validate_oauth_url(raw: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw).context("Invalid OAuth endpoint URL")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("OAUTH_URL_BLOCKED: OAuth URL must not contain embedded credentials");
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            let is_loopback = host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(|c| c == '[' || c == ']')
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if is_loopback {
                Ok(parsed)
            } else {
                bail!("OAUTH_HTTPS_REQUIRED: remote OAuth endpoint must use https:// ({raw})")
            }
        }
        other => bail!("OAUTH_URL_BLOCKED: unsupported OAuth URL scheme '{other}'"),
    }
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (pair[1] as char).to_digit(16).unwrap_or(0) as u8;
        out.push((hi << 4) | lo);
    }
    out
}

/// Compute RFC 7636 S256 `code_challenge` from an explicit `code_verifier`.
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = hex_to_bytes(&sha256_hex(verifier.as_bytes()));
    base64url_encode(&digest)
}

/// Generate a fresh 64-character PKCE verifier and S256 challenge.
pub fn generate_pkce() -> PkceChallenge {
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = pkce_s256_challenge(&verifier);
    PkceChallenge {
        verifier,
        challenge,
        method: "S256",
    }
}

fn sanitize_vault_id(prefix: &str, server_name: &str) -> String {
    let cleaned: String = server_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let hash = &sha256_hex(server_name.as_bytes())[..12];
    format!("{prefix}_{cleaned}_{hash}")
}

pub fn load_access_token(server_name: &str, scope: Option<&str>) -> Result<Option<String>> {
    let key = sanitize_vault_id("mcp_at", server_name);
    Ok(vault::get_scoped(&key, scope)?.map(|s| s.expose().to_string()))
}

pub fn load_refresh_token(server_name: &str, scope: Option<&str>) -> Result<Option<String>> {
    let key = sanitize_vault_id("mcp_rt", server_name);
    Ok(vault::get_scoped(&key, scope)?.map(|s| s.expose().to_string()))
}

pub fn save_tokens(server_name: &str, scope: Option<&str>, tokens: &OAuthTokenSet) -> Result<()> {
    let at_key = sanitize_vault_id("mcp_at", server_name);
    vault::set_scoped(&at_key, scope, &Secret::new(tokens.access_token.clone()))?;
    if let Some(ref rt) = tokens.refresh_token {
        if !rt.is_empty() {
            let rt_key = sanitize_vault_id("mcp_rt", server_name);
            vault::set_scoped(&rt_key, scope, &Secret::new(rt.clone()))?;
        }
    }
    Ok(())
}

pub fn clear_tokens(server_name: &str, scope: Option<&str>) -> Result<()> {
    let at_key = sanitize_vault_id("mcp_at", server_name);
    let rt_key = sanitize_vault_id("mcp_rt", server_name);
    vault::remove_scoped(&at_key, scope)?;
    vault::remove_scoped(&rt_key, scope)?;
    Ok(())
}

pub fn build_authorize_url(
    cfg: &McpOAuthConfig,
    redirect_uri: &str,
    pkce: &PkceChallenge,
    state: &str,
) -> Result<String> {
    let mut url = validate_oauth_url(&cfg.authorization_url)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", &cfg.client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("code_challenge", &pkce.challenge);
        pairs.append_pair("code_challenge_method", pkce.method);
        pairs.append_pair("state", state);
        if !cfg.scopes.is_empty() {
            pairs.append_pair("scope", &cfg.scopes.join(" "));
        }
    }
    Ok(url.to_string())
}

/// Bind a loopback-only (`127.0.0.1`) callback listener for the OAuth redirect.
pub fn bind_loopback_listener(port: Option<u16>) -> Result<(TcpListener, String)> {
    let listener = TcpListener::bind(("127.0.0.1", port.unwrap_or(0)))
        .context("Failed to bind loopback OAuth callback listener on 127.0.0.1")?;
    let local_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    Ok((listener, format!("http://127.0.0.1:{local_port}/callback")))
}

/// Wait for a single OAuth callback request on `listener`, verify `state`, and return `code`.
pub fn wait_for_loopback_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            bail!("OAuth authorization cancelled");
        }
        if Instant::now() >= deadline {
            bail!("OAuth authorization timed out waiting for loopback callback");
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))
                    .context("Malformed OAuth callback request")?;

                let mut code: Option<String> = None;
                let mut state: Option<String> = None;
                let mut err_param: Option<String> = None;
                for (k, v) in parsed.query_pairs() {
                    match k.as_ref() {
                        "code" => code = Some(v.into_owned()),
                        "state" => state = Some(v.into_owned()),
                        "error" => err_param = Some(v.into_owned()),
                        _ => {}
                    }
                }

                let (status_line, body, result) = if let Some(e) = err_param {
                    (
                        "HTTP/1.1 400 Bad Request",
                        "<html><body><h3>MEG OAuth failed</h3><p>You may close this tab.</p></body></html>",
                        Err(anyhow!("OAuth provider returned error: {e}")),
                    )
                } else if state.as_deref() != Some(expected_state) {
                    (
                        "HTTP/1.1 400 Bad Request",
                        "<html><body><h3>MEG OAuth state mismatch</h3></body></html>",
                        Err(anyhow!("OAUTH_STATE_MISMATCH: callback state did not match expected CSRF token")),
                    )
                } else if let Some(auth_code) = code.filter(|c| !c.is_empty()) {
                    (
                        "HTTP/1.1 200 OK",
                        "<html><body><h3>MEG OAuth complete</h3><p>You may close this tab and return to MEG.</p></body></html>",
                        Ok(auth_code),
                    )
                } else {
                    (
                        "HTTP/1.1 400 Bad Request",
                        "<html><body><h3>Missing authorization code</h3></body></html>",
                        Err(anyhow!("OAuth callback missing 'code' parameter")),
                    )
                };

                let resp = format!(
                    "{status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                return result;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

pub async fn exchange_authorization_code(
    cfg: &McpOAuthConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    timeout: Duration,
) -> Result<OAuthTokenSet> {
    let token_url = validate_oauth_url(&cfg.token_url)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", cfg.client_id.as_str()),
        ("code_verifier", code_verifier),
    ];
    let resp = client.post(token_url).form(&form).send().await?;
    parse_token_response(resp).await
}

pub async fn refresh_access_token(
    cfg: &McpOAuthConfig,
    refresh_token: &str,
    timeout: Duration,
) -> Result<OAuthTokenSet> {
    let token_url = validate_oauth_url(&cfg.token_url)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", cfg.client_id.as_str()),
    ];
    let resp = client.post(token_url).form(&form).send().await?;
    parse_token_response(resp).await
}

async fn parse_token_response(resp: reqwest::Response) -> Result<OAuthTokenSet> {
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if bytes.len() > 256 * 1024 {
        bail!("OAuth token response exceeded 256 KiB");
    }
    if !status.is_success() {
        bail!("OAuth token endpoint returned HTTP {status}");
    }
    let body: Value =
        serde_json::from_slice(&bytes).context("Invalid JSON from OAuth token endpoint")?;
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("OAuth token response missing access_token"))?
        .to_string();
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(OAuthTokenSet {
        access_token,
        refresh_token,
    })
}

/// Best-effort open of the authorization URL in the user's default browser.
pub fn open_browser_best_effort(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// Run an interactive loopback OAuth 2.1 + PKCE login flow and persist tokens in the OS Credential Vault.
pub fn authenticate_interactive(
    server_name: &str,
    cfg: &McpOAuthConfig,
    vault_scope: Option<&str>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let _ = validate_oauth_url(&cfg.authorization_url)?;
    let _ = validate_oauth_url(&cfg.token_url)?;
    let pkce = generate_pkce();
    let state = uuid::Uuid::new_v4().simple().to_string();
    let (listener, redirect_uri) = bind_loopback_listener(cfg.redirect_port)?;
    let auth_url = build_authorize_url(cfg, &redirect_uri, &pkce, &state)?;
    open_browser_best_effort(&auth_url);

    let code = wait_for_loopback_callback(listener, &state, timeout, cancel)?;
    let cfg_clone = cfg.clone();
    let verifier = pkce.verifier.clone();
    let redirect_clone = redirect_uri.clone();
    let tokens = crate::services::mcp::run_async_isolated(async move {
        exchange_authorization_code(&cfg_clone, &code, &redirect_clone, &verifier, Duration::from_secs(15)).await
    })?;
    save_tokens(server_name, vault_scope, &tokens)?;
    Ok(auth_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn pkce_s256_matches_rfc7636_appendix_b_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn oauth_url_guard_rejects_remote_http_and_embedded_creds() {
        assert!(validate_oauth_url("https://auth.example.com/authorize").is_ok());
        assert!(validate_oauth_url("http://127.0.0.1:8080/token").is_ok());
        assert!(validate_oauth_url("http://localhost:3000/token").is_ok());

        let err = validate_oauth_url("http://auth.example.com/token").unwrap_err();
        assert!(err.to_string().contains("OAUTH_HTTPS_REQUIRED"), "{err}");

        let cred_err = validate_oauth_url("https://user:pass@auth.example.com/token").unwrap_err();
        assert!(cred_err.to_string().contains("OAUTH_URL_BLOCKED"), "{cred_err}");
    }

    #[test]
    fn oauth_loopback_rejects_state_mismatch_csrf() {
        let (listener, _redirect_uri) = bind_loopback_listener(None).unwrap();
        let addr = listener.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            if let Ok(mut s) = std::net::TcpStream::connect(addr) {
                let _ = s.write_all(
                    b"GET /callback?code=abc123&state=wrong-state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                );
                let _ = s.flush();
                let mut sink = [0u8; 256];
                let _ = s.read(&mut sink);
            }
        });
        let cancel = CancellationToken(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let err = wait_for_loopback_callback(listener, "expected-state", Duration::from_secs(5), &cancel)
            .expect_err("CSRF state mismatch must fail");
        let _ = sender.join();
        assert!(err.to_string().contains("OAUTH_STATE_MISMATCH"), "{err}");
    }

    #[test]
    fn oauth_loopback_pkce_flow_vault_persistence_and_401_auto_refresh() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = rt.block_on(MockServer::start());

        // 1. Authorization code -> initial token pair
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/token"))
                .and(body_string_contains("grant_type=authorization_code"))
                .and(body_string_contains("code=test-auth-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "tok-initial-1",
                    "refresh_token": "rt-initial-1"
                })))
                .mount(&server)
                .await;

            // 2. Refresh token -> new access token
            Mock::given(method("POST"))
                .and(path("/token"))
                .and(body_string_contains("grant_type=refresh_token"))
                .and(body_string_contains("refresh_token=rt-initial-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "tok-refreshed-2",
                    "refresh_token": "rt-refreshed-2"
                })))
                .mount(&server)
                .await;

            // 3. MCP endpoint rejects initial token with 401, accepts refreshed token with 200
            Mock::given(method("POST"))
                .and(path("/mcp"))
                .and(header("authorization", "Bearer tok-initial-1"))
                .respond_with(ResponseTemplate::new(401))
                .mount(&server)
                .await;

            Mock::given(method("POST"))
                .and(path("/mcp"))
                .and(header("authorization", "Bearer tok-refreshed-2"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "ok": true }
                })))
                .mount(&server)
                .await;
        });

        let cfg = McpOAuthConfig {
            authorization_url: format!("{}/authorize", server.uri()),
            token_url: format!("{}/token", server.uri()),
            client_id: "meg-test-client".into(),
            scopes: vec!["mcp:read".into()],
            redirect_port: None,
        };
        let scope = format!("oauth-test-{}", uuid::Uuid::new_v4().simple());
        let server_name = "remote-oauth-mcp";

        // Simulate loopback callback
        let pkce = generate_pkce();
        let state = "csrf-state-123";
        let (listener, redirect_uri) = bind_loopback_listener(None).unwrap();
        let auth_url = build_authorize_url(&cfg, &redirect_uri, &pkce, state).unwrap();
        assert!(auth_url.contains("code_challenge_method=S256"), "{auth_url}");

        let addr = listener.local_addr().unwrap();
        let caller = std::thread::spawn(move || {
            if let Ok(mut s) = std::net::TcpStream::connect(addr) {
                let _ = s.write_all(
                    b"GET /callback?code=test-auth-code&state=csrf-state-123 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                );
                let _ = s.flush();
                let mut sink = [0u8; 256];
                let _ = s.read(&mut sink);
            }
        });
        let cancel = CancellationToken(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let code = wait_for_loopback_callback(listener, state, Duration::from_secs(5), &cancel).unwrap();
        let _ = caller.join();
        assert_eq!(code, "test-auth-code");

        // Exchange code and persist in OS Credential Vault
        let tokens = rt
            .block_on(exchange_authorization_code(
                &cfg,
                &code,
                &redirect_uri,
                &pkce.verifier,
                Duration::from_secs(5),
            ))
            .unwrap();
        save_tokens(server_name, Some(&scope), &tokens).unwrap();
        assert_eq!(
            load_access_token(server_name, Some(&scope)).unwrap().as_deref(),
            Some("tok-initial-1")
        );

        // Drive HttpTransport against /mcp: 401 triggers refresh -> retry succeeds with 200
        let transport = crate::services::mcp::HttpTransport::new_with_oauth(
            &format!("{}/mcp", server.uri()),
            std::collections::HashMap::new(),
            Some(OAuthContext {
                server_name: server_name.into(),
                config: cfg,
                vault_scope: Some(scope.clone()),
            }),
        )
        .unwrap();
        let res = transport
            .request("ping", serde_json::json!({}), Duration::from_secs(5), &cancel)
            .unwrap();
        assert_eq!(res["ok"], serde_json::json!(true));
        assert_eq!(
            load_access_token(server_name, Some(&scope)).unwrap().as_deref(),
            Some("tok-refreshed-2")
        );

        // Cleanup OS Credential Vault
        clear_tokens(server_name, Some(&scope)).unwrap();
        assert!(load_access_token(server_name, Some(&scope)).unwrap().is_none());
        assert!(load_refresh_token(server_name, Some(&scope)).unwrap().is_none());
    }
}
